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

/// Opaque integer slot handle for a `.nui` binding (`Doc::bind_handle`, `Doc::set_id`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BindId(u32);

/// Precomputed indices from bindings, declaration slots, window fields and tweens to the
/// `dyn_props` reading them; rebuilt lazily when `dyn_props` or the sheet's plan changes.
struct PropIndex {
    plan_epoch: u64,
    binds: Vec<Vec<u32>>,
    decls: Vec<Vec<u32>>,
    window: Vec<u32>,
    tween: Vec<u32>,
}

impl PropIndex {
    fn new(plan_epoch: u64, decl_count: usize, bind_count: usize) -> Self {
        PropIndex {
            plan_epoch,
            binds: vec![Vec::new(); bind_count],
            decls: vec![Vec::new(); decl_count],
            window: Vec::new(),
            tween: Vec::new(),
        }
    }

    fn insert_prop(&mut self, idx: u32, p: &DynProp) {
        for &b in &p.bind_ids {
            let slot = b.0 as usize;
            if self.binds.len() <= slot {
                self.binds.resize_with(slot + 1, Vec::new);
            }
            let v = &mut self.binds[slot];
            if v.last() != Some(&idx) {
                v.push(idx);
            }
        }
        for &slot in &p.decl_slots {
            if let Some(v) = self.decls.get_mut(slot as usize) {
                if v.last() != Some(&idx) {
                    v.push(idx);
                }
            }
        }
        if p.window && self.window.last() != Some(&idx) {
            self.window.push(idx);
        }
        if p.tween && self.tween.last() != Some(&idx) {
            self.tween.push(idx);
        }
    }
}

/// A parsed document bound to a UI: named elements, bindings, and the sheet for later
/// instantiation of components (lists).
/// What a doc keeps about the elements it built, per element: their names, the bindings and
/// expressions their properties read, their `@key` texts and their per-unit programs; and the
/// index from bindings, declarations, window fields and tweens to the expressions reading them,
/// dropped whenever those change.
#[derive(Default)]
struct Records {
    ids: HashMap<String, Id>,
    /// Direct property bindings indexed by `BindId`.
    binds: Vec<Vec<(Id, String)>>,
    /// Properties written as expressions, with what they read.
    dyn_props: Vec<DynProp>,
    /// Properties written `@key` in the sheet: (element, property, key).
    keyed: Vec<(Id, String, String)>,
    /// Texts drawn per unit (`u-*`).
    unit_progs: Vec<units::UnitProg>,
    /// Reverse index to `dyn_props` (bindings, decl slots, window, tweens); rebuilt when changed.
    bind_index: Option<PropIndex>,
}

impl Records {
    /// The records of elements `alive` says are gone are dropped; the tween sites of the gone
    /// expressions are returned.
    fn retain_alive(&mut self, alive: impl Fn(Id) -> bool) -> HashSet<u64> {
        for l in &mut self.binds {
            l.retain(|(id, _)| alive(*id));
        }
        self.ids.retain(|_, id| alive(*id));
        self.keyed.retain(|(id, _, _)| alive(*id));
        let dead = self.dyn_props.iter().filter(|p| !alive(p.id)).map(|p| p.site).collect();
        self.dyn_props.retain(|p| alive(p.id));
        self.unit_progs.retain(|p| alive(p.id));
        self.bind_index = None;
        dead
    }

    /// A property written as an expression is kept; an existing index is updated in place.
    fn push_prop(&mut self, p: DynProp) {
        if let Some(ix) = &mut self.bind_index {
            if ix.plan_epoch == p.compiled_epoch {
                let idx = self.dyn_props.len() as u32;
                ix.insert_prop(idx, &p);
            } else {
                self.bind_index = None;
            }
        }
        self.dyn_props.push(p);
    }
}

enum CompiledDecl {
    Let { name: String, site: u64, code: CompiledEx, is_final: bool },
    Latch { name: String, site: u64, enter: CompiledEx, keep: CompiledEx, is_final: bool },
}

impl CompiledDecl {
    fn name(&self) -> &str {
        match self {
            CompiledDecl::Let { name, .. } | CompiledDecl::Latch { name, .. } => name,
        }
    }

    fn name_and_final(&self) -> (&str, bool) {
        match self {
            CompiledDecl::Let { name, is_final, .. } | CompiledDecl::Latch { name, is_final, .. } => (name, *is_final),
        }
    }
}

/// Precomputed dependency graph and compiled bytecode for a `Sheet`'s declarations.
#[derive(Default)]
struct DeclPlan {
    /// Monotonic epoch incremented each time the plan is rebuilt for a new sheet.
    epoch: u64,
    /// Compiled declarations, 1-to-1 with `sheet.decls` in topological (source) order.
    decls: Vec<CompiledDecl>,
    /// Final slot index for each declared name.
    final_slots: HashMap<String, u32>,
    /// For each decl `i`, later decls `j > i` that directly read decl `i`.
    decl_dependents: Vec<Vec<u32>>,
    /// Decls that directly read any `window.*` field.
    window_decls: Vec<u32>,
    /// For each `$binding` slot read by any decl, the decls that directly read it.
    bind_decls: Vec<Vec<u32>>,
    /// Decls that contain any `tween(...)` call.
    tween_decls: Vec<u32>,
    /// Decls with a self/forward reference to another decl name (evaluated on any update).
    dynamic_decls: Vec<u32>,
}

impl DeclPlan {
    fn build(sheet: &Sheet, epoch: u64, intern: &mut dyn FnMut(&str) -> BindId) -> Self {
        let n = sheet.decls.len();
        let mut final_slots: HashMap<String, u32> = HashMap::default();
        for (i, d) in sheet.decls.iter().enumerate() {
            let name = match d {
                Decl::Let(n, _) | Decl::Latch(n, _, _) => n,
            };
            final_slots.insert(name.clone(), i as u32);
        }
        let mut decls = Vec::with_capacity(n);
        let mut decl_dependents = vec![Vec::new(); n];
        let mut window_decls = Vec::new();
        let mut bind_decls: Vec<Vec<u32>> = Vec::new();
        let mut tween_decls = Vec::new();
        let mut dynamic_decls = Vec::new();
        let mut visible_slots: HashMap<String, u32> = HashMap::default();
        for (i, d) in sheet.decls.iter().enumerate() {
            let idx = i as u32;
            let (name, compiled, deps) = match d {
                Decl::Let(name, ex) => {
                    let (code, deps) = CompiledEx::compile(sheet, &visible_slots, Some(&final_slots), ex, intern);
                    let is_final = final_slots.get(name) == Some(&idx);
                    (name, CompiledDecl::Let { name: name.clone(), site: site_of(name), code, is_final }, deps)
                }
                Decl::Latch(name, enter, keep) => {
                    let (c_enter, mut deps) =
                        CompiledEx::compile(sheet, &visible_slots, Some(&final_slots), enter, intern);
                    let (c_keep, d_keep) = CompiledEx::compile(sheet, &visible_slots, Some(&final_slots), keep, intern);
                    deps.merge(d_keep);
                    deps.finish();
                    let is_final = final_slots.get(name) == Some(&idx);
                    (
                        name,
                        CompiledDecl::Latch {
                            name: name.clone(),
                            site: site_of(name),
                            enter: c_enter,
                            keep: c_keep,
                            is_final,
                        },
                        deps,
                    )
                }
            };
            decls.push(compiled);
            for src in deps.decl_slots {
                decl_dependents[src as usize].push(idx);
            }
            if deps.window {
                window_decls.push(idx);
            }
            for bid in deps.bind_ids {
                let slot = bid.0 as usize;
                if bind_decls.len() <= slot {
                    bind_decls.resize_with(slot + 1, Vec::new);
                }
                bind_decls[slot].push(idx);
            }
            if deps.tween {
                tween_decls.push(idx);
            }
            if deps.forward_ref {
                dynamic_decls.push(idx);
            }
            visible_slots.insert(name.clone(), idx);
        }
        DeclPlan { epoch, decls, final_slots, decl_dependents, window_decls, bind_decls, tween_decls, dynamic_decls }
    }
}

pub struct Doc {
    pub(crate) sheet: std::rc::Rc<Sheet>,
    /// What it keeps about the elements it built.
    rec: Records,
    bind_ids: HashMap<String, BindId>,
    bind_names: Vec<String>,
    bind_vals: Vec<Option<Val>>,
    bind_dirty: Vec<bool>,
    dirty_bind_ids: Vec<u32>,
    /// Reusable scratch buffer of dirty `BindId`s drained during `update`.
    scratch_dirty_binds: Vec<u32>,
    /// Reusable list of `dyn_props` indices to evaluate in an update pass.
    hit: Vec<u32>,
    /// Final declaration values kept in sync for `Doc::num`/`flag` and per-unit programs.
    lets: HashMap<String, Val>,
    /// Precomputed declaration dependency graph and compiled bytecode for `sheet`.
    plan: DeclPlan,
    /// Weak pointer to the `Sheet` `plan` was built from (detects reloads without pointer ABA).
    plan_sheet: std::rc::Weak<Sheet>,
    /// Dense slot values matching `plan.decls` 1-to-1.
    decl_vals: Vec<Val>,
    /// Whether each slot in `decl_vals` has been evaluated under the current plan.
    decl_set: Vec<bool>,
    /// Reusable dirty flags for topological declaration propagation.
    decl_dirty: Vec<bool>,
    /// Reusable list of declaration slots whose value changed in the current update.
    moved_decls: Vec<u32>,
    /// Reusable register buffer for `CompiledEx::eval` (zero per-frame heap allocation).
    eval_regs: Vec<Val>,
    moved_names: HashSet<String>,
    tweens: HashMap<(u64, u32), Tween>,
    tweening: bool,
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
    compiled: CompiledVal,
    compiled_epoch: u64,
    last: Option<Val>,
    /// Declaration slots in `plan` this expression directly reads.
    decl_slots: Vec<u32>,
    bind_ids: Vec<BindId>,
    tween: bool,
    /// It reads `window.*` itself (a let it reads that does is in `decl_slots`).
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
        [self.rec.ids.len(), self.rec.binds.iter().map(Vec::len).sum(), self.rec.dyn_props.len(), self.tweens.len()]
    }
    pub fn new(sheet: Sheet) -> Self {
        Doc {
            sheet: std::rc::Rc::new(sheet),
            rec: Records::default(),
            bind_ids: HashMap::default(),
            bind_names: Vec::new(),
            bind_vals: Vec::new(),
            bind_dirty: Vec::new(),
            dirty_bind_ids: Vec::new(),
            scratch_dirty_binds: Vec::new(),
            hit: Vec::new(),
            lets: HashMap::default(),
            plan: DeclPlan::default(),
            plan_sheet: std::rc::Weak::new(),
            decl_vals: Vec::new(),
            decl_set: Vec::new(),
            decl_dirty: Vec::new(),
            moved_decls: Vec::new(),
            eval_regs: Vec::new(),
            moved_names: HashSet::default(),
            tweens: HashMap::default(),
            tweening: false,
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

    fn alloc_bind_slot(
        bind_ids: &mut HashMap<String, BindId>,
        bind_names: &mut Vec<String>,
        bind_vals: &mut Vec<Option<Val>>,
        bind_dirty: &mut Vec<bool>,
        name: &str,
    ) -> BindId {
        if let Some(&id) = bind_ids.get(name) {
            return id;
        }
        let idx = bind_names.len();
        let id = BindId(idx as u32);
        bind_ids.insert(name.to_string(), id);
        bind_names.push(name.to_string());
        bind_vals.push(None);
        bind_dirty.push(false);
        id
    }

    /// Returns the integer slot handle for binding `name`, creating the slot on first lookup.
    /// Subsequent updates through [`Self::set_id`] avoid hashing and string allocation.
    pub fn bind_handle(&mut self, name: &str) -> BindId {
        Self::alloc_bind_slot(&mut self.bind_ids, &mut self.bind_names, &mut self.bind_vals, &mut self.bind_dirty, name)
    }

    pub(super) fn value_of(&self, name: &str) -> Option<&Val> {
        let id = *self.bind_ids.get(name)?;
        self.bind_vals.get(id.0 as usize)?.as_ref()
    }

    /// Rebuilds the declaration plan whenever `self.sheet` was replaced (first use or reload).
    fn ensure_plan(&mut self) {
        if self.plan.epoch != 0 && std::ptr::eq(self.plan_sheet.as_ptr(), std::rc::Rc::as_ptr(&self.sheet)) {
            return;
        }
        let next_epoch = self.plan.epoch.wrapping_add(1).max(1);
        let mut intern = |name: &str| {
            Self::alloc_bind_slot(
                &mut self.bind_ids,
                &mut self.bind_names,
                &mut self.bind_vals,
                &mut self.bind_dirty,
                name,
            )
        };
        self.plan = DeclPlan::build(&self.sheet, next_epoch, &mut intern);
        self.plan_sheet = std::rc::Rc::downgrade(&self.sheet);
        let n = self.plan.decls.len();
        self.decl_vals.clear();
        self.decl_vals.reserve(n);
        for d in &self.plan.decls {
            let init = match self.lets.get(d.name()) {
                Some(prev) => prev.clone(),
                None => match d {
                    CompiledDecl::Let { .. } => Val::Num(0.0),
                    CompiledDecl::Latch { .. } => Val::Bool(false),
                },
            };
            self.decl_vals.push(init);
        }
        self.decl_set.clear();
        self.decl_set.resize(n, false);
        self.decl_dirty.clear();
        self.decl_dirty.resize(n, false);
        self.lets.retain(|k, _| self.plan.final_slots.contains_key(k));
        self.rec.bind_index = None;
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
        for (slot, list) in self.rec.binds.iter().enumerate() {
            if let Some(Some(v @ Val::Key(_))) = self.bind_vals.get(slot) {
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

    fn eval_decl(&mut self, i: usize) -> Val {
        let mut ctx = EvalCtx {
            sheet: &self.sheet,
            decl_vals: &self.decl_vals,
            lets: &self.lets,
            bind_vals: &self.bind_vals,
            tweens: &mut self.tweens,
            win: self.win,
            now: self.now,
            site: 0,
            tweening: false,
        };
        let v = match &self.plan.decls[i] {
            CompiledDecl::Let { site, code, .. } => {
                ctx.site = *site;
                code.eval(&mut ctx, &mut self.eval_regs)
            }
            CompiledDecl::Latch { site, enter, keep, .. } => {
                ctx.site = *site;
                let on = truth(&ctx.decl_vals[i]);
                let code = if on { keep } else { enter };
                let raw = code.eval(&mut ctx, &mut self.eval_regs);
                Val::Bool(truth(&raw))
            }
        };
        self.tweening |= ctx.tweening;
        v
    }

    fn sync_let(&mut self, i: usize, val: &Val) {
        let (name, is_final) = self.plan.decls[i].name_and_final();
        if !is_final {
            return;
        }
        if let Some(slot) = self.lets.get_mut(name) {
            if slot != val {
                slot.clone_from(val);
            }
        } else {
            self.lets.insert(name.to_string(), val.clone());
        }
    }

    /// A property's new value is applied when it moved, and kept as the last applied.
    fn show(ui: &mut Ui, sheet: &Sheet, p: &mut DynProp, v: Val) {
        if p.last.as_ref() != Some(&v) {
            apply(ui, sheet, p.id, &p.prop, &v);
            p.last = Some(v);
        }
    }

    /// Evaluates every let and latch in source order; the names whose value moved go to `moved`.
    fn eval_decls(&mut self, mut moved: Option<&mut HashSet<String>>) {
        self.ensure_plan();
        let n = self.plan.decls.len();
        for i in 0..n {
            let v = self.eval_decl(i);
            let changed = !self.decl_set[i] || self.decl_vals[i] != v;
            if changed {
                self.decl_set[i] = true;
                self.sync_let(i, &v);
                self.decl_vals[i] = v;
                if let Some(m) = moved.as_deref_mut() {
                    let (name, is_final) = self.plan.decls[i].name_and_final();
                    if is_final {
                        m.insert(name.to_string());
                    }
                }
            }
        }
    }

    /// Evaluates dirty declarations in topological order with value-change cutoff.
    /// Records the slots whose value actually changed in `self.moved_decls`.
    fn propagate_decls(&mut self, all: bool, window: bool, tweening: bool, changed_binds: &[u32]) {
        self.moved_decls.clear();
        let n = self.plan.decls.len();
        if n == 0 {
            return;
        }
        let mut first_dirty = n;
        if all {
            self.decl_dirty.fill(true);
            first_dirty = 0;
        } else {
            if window {
                for &i in &self.plan.window_decls {
                    let idx = i as usize;
                    self.decl_dirty[idx] = true;
                    first_dirty = first_dirty.min(idx);
                }
            }
            if tweening {
                for &i in &self.plan.tween_decls {
                    let idx = i as usize;
                    self.decl_dirty[idx] = true;
                    first_dirty = first_dirty.min(idx);
                }
            }
            for &b in changed_binds {
                if let Some(list) = self.plan.bind_decls.get(b as usize) {
                    for &i in list {
                        let idx = i as usize;
                        self.decl_dirty[idx] = true;
                        first_dirty = first_dirty.min(idx);
                    }
                }
            }
            if !self.plan.dynamic_decls.is_empty() {
                for &i in &self.plan.dynamic_decls {
                    let idx = i as usize;
                    self.decl_dirty[idx] = true;
                    first_dirty = first_dirty.min(idx);
                }
            }
        }
        for i in first_dirty..n {
            if !self.decl_dirty[i] {
                continue;
            }
            self.decl_dirty[i] = false;
            let new_val = self.eval_decl(i);
            if self.decl_set[i] && self.decl_vals[i] == new_val {
                continue;
            }
            self.decl_set[i] = true;
            self.sync_let(i, &new_val);
            self.decl_vals[i] = new_val;
            self.moved_decls.push(i as u32);
            for &dep in &self.plan.decl_dependents[i] {
                self.decl_dirty[dep as usize] = true;
            }
        }
    }

    fn recompile_stale_props(&mut self) {
        let epoch = self.plan.epoch;
        let mut intern = |name: &str| {
            Self::alloc_bind_slot(
                &mut self.bind_ids,
                &mut self.bind_names,
                &mut self.bind_vals,
                &mut self.bind_dirty,
                name,
            )
        };
        for p in &mut self.rec.dyn_props {
            if p.compiled_epoch != epoch {
                let (compiled, deps) = CompiledVal::compile(&self.sheet, &self.plan.final_slots, &p.expr, &mut intern);
                p.compiled = compiled;
                p.compiled_epoch = epoch;
                p.decl_slots = deps.decl_slots;
                p.bind_ids = deps.bind_ids;
                p.tween = deps.tween;
                p.window = deps.window;
            }
        }
    }

    fn ensure_prop_index(&mut self) {
        let epoch = self.plan.epoch;
        if self.rec.bind_index.as_ref().is_some_and(|ix| ix.plan_epoch == epoch) {
            return;
        }
        self.recompile_stale_props();
        let mut ix = PropIndex::new(epoch, self.plan.decls.len(), self.bind_names.len());
        for (i, p) in self.rec.dyn_props.iter().enumerate() {
            ix.insert_prop(i as u32, p);
        }
        self.rec.bind_index = Some(ix);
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
        if !window && self.dirty_bind_ids.is_empty() && !self.tweening {
            self.update_units(ui);
            return false;
        }
        self.ensure_plan();
        let tweening = std::mem::replace(&mut self.tweening, false);
        self.last_key = Some(key);
        let mut changed_binds = std::mem::take(&mut self.scratch_dirty_binds);
        changed_binds.clear();
        std::mem::swap(&mut self.dirty_bind_ids, &mut changed_binds);
        for &b in &changed_binds {
            if let Some(d) = self.bind_dirty.get_mut(b as usize) {
                *d = false;
            }
        }
        self.propagate_decls(all, window, tweening, &changed_binds);
        if all {
            self.recompile_stale_props();
            for p in &mut self.rec.dyn_props {
                if !ui.tree.alive(p.id) {
                    continue;
                }
                let mut ctx = EvalCtx {
                    sheet: &self.sheet,
                    decl_vals: &self.decl_vals,
                    lets: &self.lets,
                    bind_vals: &self.bind_vals,
                    tweens: &mut self.tweens,
                    win: self.win,
                    now: self.now,
                    site: p.site,
                    tweening: false,
                };
                let v = p.compiled.eval(&mut ctx, &mut self.eval_regs);
                self.tweening |= ctx.tweening;
                Self::show(ui, &self.sheet, p, v);
            }
        } else {
            self.ensure_prop_index();
            self.hit.clear();
            if let Some(ix) = &self.rec.bind_index {
                if window {
                    self.hit.extend_from_slice(&ix.window);
                }
                if tweening {
                    self.hit.extend_from_slice(&ix.tween);
                }
                for &b in &changed_binds {
                    if let Some(list) = ix.binds.get(b as usize) {
                        self.hit.extend_from_slice(list);
                    }
                }
                for &slot in &self.moved_decls {
                    if let Some(list) = ix.decls.get(slot as usize) {
                        self.hit.extend_from_slice(list);
                    }
                }
            }
            if self.hit.len() > 1 {
                self.hit.sort_unstable();
                self.hit.dedup();
            }
            for &idx in &self.hit {
                let p = &mut self.rec.dyn_props[idx as usize];
                if !ui.tree.alive(p.id) {
                    continue;
                }
                let mut ctx = EvalCtx {
                    sheet: &self.sheet,
                    decl_vals: &self.decl_vals,
                    lets: &self.lets,
                    bind_vals: &self.bind_vals,
                    tweens: &mut self.tweens,
                    win: self.win,
                    now: self.now,
                    site: p.site,
                    tweening: false,
                };
                let v = p.compiled.eval(&mut ctx, &mut self.eval_regs);
                self.tweening |= ctx.tweening;
                Self::show(ui, &self.sheet, p, v);
            }
        }
        if !self.rec.unit_progs.is_empty() {
            let mut moved_names = std::mem::take(&mut self.moved_names);
            moved_names.clear();
            for &slot in &self.moved_decls {
                let (name, is_final) = self.plan.decls[slot as usize].name_and_final();
                if is_final {
                    moved_names.insert(name.to_string());
                }
            }
            self.units_touched(&changed_binds, &moved_names, window);
            moved_names.clear();
            self.moved_names = moved_names;
        }
        self.update_units(ui);
        changed_binds.clear();
        self.scratch_dirty_binds = changed_binds;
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
        // Preserve `plan_sheet` across `Rc::make_mut`: adopt only adds styles/components, never
        // decls or tokens, so cloning `Sheet` must not trigger a spurious `DeclPlan` rebuild.
        let same_plan =
            self.plan.epoch != 0 && std::ptr::eq(self.plan_sheet.as_ptr(), std::rc::Rc::as_ptr(&self.sheet));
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
        if same_plan {
            self.plan_sheet = std::rc::Rc::downgrade(&self.sheet);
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
        for (i, name) in self.bind_names.iter().enumerate() {
            if name.starts_with(&pre) {
                self.bind_vals[i] = None;
                self.bind_dirty[i] = false;
            }
        }
    }

    /// Forgets an adopted fragment's names (its instances are the caller's to remove).
    pub fn drop_adopted(&mut self, a: &Adopted) {
        self.forget_key(&a.key);
    }

    /// Forgets the styles, components and binding values taken in under `key` (`adopt`).
    fn forget_key(&mut self, key: &str) {
        let pre = under(key, "");
        let same_plan =
            self.plan.epoch != 0 && std::ptr::eq(self.plan_sheet.as_ptr(), std::rc::Rc::as_ptr(&self.sheet));
        let sheet = std::rc::Rc::make_mut(&mut self.sheet);
        sheet.styles.retain(|k, _| !k.starts_with(&pre));
        sheet.components.retain(|k, _| !k.starts_with(&pre));
        if same_plan {
            self.plan_sheet = std::rc::Rc::downgrade(&self.sheet);
        }
        for (i, name) in self.bind_names.iter().enumerate() {
            if name.starts_with(&pre) {
                self.bind_vals[i] = None;
                self.bind_dirty[i] = false;
            }
        }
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

    /// Sets binding slot `id` directly by index (zero hashing, zero string allocation) and
    /// updates every element directly bound to it.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set_id(&mut self, ui: &mut Ui, id: BindId, v: impl Into<Val>) {
        let slot = id.0 as usize;
        let Some(val_slot) = self.bind_vals.get_mut(slot) else { return };
        let v = v.into();
        if val_slot.as_ref() == Some(&v) {
            return;
        }
        *val_slot = Some(v.clone());
        if !self.bind_dirty[slot] {
            self.bind_dirty[slot] = true;
            self.dirty_bind_ids.push(id.0);
        }
        if let Some(list) = self.rec.binds.get_mut(slot) {
            list.retain(|(el_id, _)| ui.tree.alive(*el_id));
            for (el_id, prop) in list.iter() {
                apply(ui, &self.sheet, *el_id, prop, &v);
            }
        }
    }

    /// Sets binding `name` and updates every element that reads it.
    #[cfg_attr(any(debug_assertions, test), track_caller)]
    pub fn set(&mut self, ui: &mut Ui, name: &str, v: impl Into<Val>) {
        let id = self.bind_handle(name);
        self.set_id(ui, id, v);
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
            let mut batch = PropBatch::new(*ui.tree.el(first).layout(), ui.tree.el(first).visual());
            for (k, v) in &n.props {
                if !comp.params.contains(k) {
                    self.prop_batched(ui, sheet, first, (k, &subst(v, env)), n.line, &mut batch)?;
                }
            }
            if batch.layout_dirty {
                let l = batch.layout;
                ui.tree.set_layout(first, |dst| *dst = l);
            }
            if batch.visual_dirty {
                let v = batch.visual;
                ui.tree.set_visual(first, |dst| *dst = v);
            }
            for c in &n.children {
                self.inst(ui, first, c, ctx)?;
            }
            return Ok(first);
        }
        let (layout, visual, content) =
            kind_defaults(&n.kind).ok_or(Error::parse(n.line, format!("unknown element {}", n.kind)))?;
        let mut batch = PropBatch::new(layout, visual.clone());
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
                self.prop_batched(ui, sheet, id, (k, &subst(v, env)), n.line, &mut batch)?;
            }
        }
        for c in &n.classes {
            let st = sheet.styles.get(c).ok_or(Error::parse(n.line, format!("no style .{c}")))?;
            for (k, v) in st {
                self.prop_batched(ui, sheet, id, (k, &subst(v, env)), n.line, &mut batch)?;
            }
        }
        for (k, v) in &n.props {
            self.prop_batched(ui, sheet, id, (k, &subst(v, env)), n.line, &mut batch)?;
        }
        if batch.layout_dirty {
            let l = batch.layout;
            ui.tree.set_layout(id, |dst| *dst = l);
        }
        if batch.visual_dirty {
            let v = batch.visual;
            ui.tree.set_visual(id, |dst| *dst = v);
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
    fn prop_batched(
        &mut self,
        ui: &mut Ui,
        sheet: &Sheet,
        id: Id,
        (k, v): (&str, &Val),
        line: usize,
        batch: &mut PropBatch,
    ) -> Result<(), Error> {
        if units::PROPS.contains(&k) {
            self.unit_prop(id, k, v);
            return Ok(());
        }
        if let Val::Bind(name) = v {
            let bid = self.bind_handle(name);
            let slot = bid.0 as usize;
            if self.rec.binds.len() <= slot {
                self.rec.binds.resize_with(slot + 1, Vec::new);
            }
            self.rec.binds[slot].push((id, k.to_string()));
            if let Some(cur) = self.bind_vals[slot].clone() {
                apply_batched(ui, sheet, id, k, &cur, Some(batch));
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
            if !apply_batched(ui, sheet, id, k, v, Some(batch)) {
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
            self.ensure_plan();
            let site = property_site(id, k);
            let mut intern = |name: &str| {
                Self::alloc_bind_slot(
                    &mut self.bind_ids,
                    &mut self.bind_names,
                    &mut self.bind_vals,
                    &mut self.bind_dirty,
                    name,
                )
            };
            let (compiled, deps) = CompiledVal::compile(&self.sheet, &self.plan.final_slots, v, &mut intern);
            let mut ctx = EvalCtx {
                sheet: &self.sheet,
                decl_vals: &self.decl_vals,
                lets: &self.lets,
                bind_vals: &self.bind_vals,
                tweens: &mut self.tweens,
                win: self.win,
                now: self.now,
                site,
                tweening: false,
            };
            let now = compiled.eval(&mut ctx, &mut self.eval_regs);
            self.tweening |= ctx.tweening;
            self.rec.push_prop(DynProp {
                id,
                prop: k.to_string(),
                expr: v.clone(),
                compiled,
                compiled_epoch: self.plan.epoch,
                last: Some(now.clone()),
                decl_slots: deps.decl_slots,
                bind_ids: deps.bind_ids,
                tween: deps.tween,
                window: deps.window,
                site,
            });
            if !apply_batched(ui, sheet, id, k, &now, Some(batch)) {
                return Err(Error::parse(line, format!("bad property {k}: {now:?}")));
            }
            return Ok(());
        }
        if !apply_batched(ui, sheet, id, k, v, Some(batch)) {
            return Err(Error::parse(line, format!("bad property {k}: {v:?}")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytecode_short_circuit_and_cutoff_propagation() {
        let src = r#"
token base-pad = 12;
let raw = $x * 2;
let clamped = min(raw, 100);
let derived = clamped + base-pad;
latch wide { enter: window.w >= 800; keep: window.w >= 700; }
let gated = $arm && tween(10, $flip, 200ms) > 0;
let choice = wide ? derived : 0;
Column #root {
    Box #a { width: choice; height: derived; opacity: $arm || $fallback ? 1 : 0.25; }
    Box #b { padding: clamped, base-pad; bg: mix(#000000, #ffffff, clamp($t, 0, 1)); }
}
"#;
        let mut ui = Ui::new(900, 600, 1.0);
        let mut doc = Doc::new(parse(src).unwrap());
        doc.set(&mut ui, "x", 30.0);
        doc.set(&mut ui, "arm", false);
        doc.set(&mut ui, "flip", false);
        doc.set(&mut ui, "fallback", false);
        doc.set(&mut ui, "t", 0.5);
        let root = ui.tree.root();
        doc.build(&mut ui, root).unwrap();
        doc.update(&mut ui);
        assert_eq!(doc.num("raw"), 60.0);
        assert_eq!(doc.num("clamped"), 60.0);
        assert_eq!(doc.num("derived"), 72.0);
        assert!(doc.flag("wide"));
        assert_eq!(doc.num("choice"), 72.0);
        // Short-circuit: `$arm` is false, so `tween(...)` inside `gated` was never instantiated.
        assert_eq!(doc.tweens.len(), 0);
        let a = doc.id("a");
        let b = doc.id("b");
        assert_eq!(ui.tree.el(a).layout().width, Len::Px(72.0));
        assert!((ui.tree.el(a).visual().opacity - 0.25).abs() < 1e-4);
        assert_eq!(ui.tree.el(b).layout().padding, [60.0, 12.0, 60.0, 12.0]);

        // Move `$x` past the clamp ceiling twice: the second move is cut off at `clamped`.
        doc.set(&mut ui, "x", 60.0);
        doc.update(&mut ui);
        assert_eq!(doc.num("clamped"), 100.0);
        assert_eq!(doc.num("derived"), 112.0);
        assert_eq!(ui.tree.el(a).layout().width, Len::Px(112.0));

        doc.set(&mut ui, "x", 80.0);
        doc.update(&mut ui);
        assert_eq!(doc.num("raw"), 160.0);
        assert_eq!(doc.num("clamped"), 100.0);
        // Only slot 0 (`raw`) moved; `clamped`, `derived`, `choice` were cut off.
        assert_eq!(doc.moved_decls, [0]);
        assert!(doc.hit.is_empty(), "cutoff prevented unnecessary dyn_prop re-evaluation");

        // Latch stays `true` inside hysteresis band [700, 800): cut off, downstream untouched.
        ui.resize(750, 600, 1.0);
        doc.update(&mut ui);
        assert!(doc.flag("wide"));
        assert!(doc.moved_decls.is_empty());

        // Dropping below 700 flips the latch and updates `#a.width`.
        ui.resize(650, 600, 1.0);
        doc.update(&mut ui);
        assert!(!doc.flag("wide"));
        assert_eq!(doc.num("choice"), 0.0);
        assert_eq!(ui.tree.el(a).layout().width, Len::Px(0.0));
    }

    #[test]
    fn reload_recompiles_decl_plan_and_surviving_mounted_props() {
        let host = r#"
let w = $x * 2;
Column #root {
    Box #box { width: w; height: 20; }
}
"#;
        let frag = parse_fragment(
            "component Badge() { Box #b { width: $n + 10; height: 10; } }",
            &Profile { kinds: &["Box"], props: &["width", "height"], max_bytes: 1024, max_nodes: 16 },
            None,
        )
        .unwrap();
        let mut ui = Ui::new(800, 600, 1.0);
        let mut doc = Doc::new(parse(host).unwrap());
        doc.set(&mut ui, "x", 50.0);
        let root = ui.tree.root();
        doc.build(&mut ui, root).unwrap();
        let m = doc.mount(&mut ui, doc.id("root"), &frag, "Badge", &[], "m:").unwrap();
        doc.set_in(&mut ui, &m, "n", 5.0);
        doc.update(&mut ui);
        let bx = doc.id("box");
        let mb = doc.get_in(&m, "b").unwrap();
        assert_eq!(ui.tree.el(bx).layout().width, Len::Px(100.0));
        assert_eq!(ui.tree.el(mb).layout().width, Len::Px(15.0));

        // Reload shifts `w` from slot 0 to slot 1 and changes its formula.
        let reloaded = r#"
let offset = 25;
let w = $x * 3 + offset;
Column #root {
    Box #box { width: w; height: 20; }
}
"#;
        doc.reload(&mut ui, parse(reloaded).unwrap()).unwrap();
        doc.update(&mut ui);
        assert_eq!(ui.tree.el(bx).layout().width, Len::Px(175.0));
        doc.set_in(&mut ui, &m, "n", 20.0);
        doc.update(&mut ui);
        assert_eq!(ui.tree.el(mb).layout().width, Len::Px(30.0));
    }

    #[test]
    fn bind_handle_set_id_updates_direct_and_expr_bindings() {
        let src = r#"
let doubled = $n * 2;
Column #root {
    Box #a { width: doubled; height: 10; }
    Text #t { text: $label; }
}
"#;
        let mut ui = Ui::new(400, 300, 1.0);
        let mut doc = Doc::new(parse(src).unwrap());
        let root = ui.tree.root();
        doc.build(&mut ui, root).unwrap();
        let n_id = doc.bind_handle("n");
        let label_id = doc.bind_handle("label");
        assert_eq!(n_id, doc.bind_handle("n"));
        assert_ne!(n_id, label_id);
        doc.set_id(&mut ui, n_id, 15.0);
        doc.set_id(&mut ui, label_id, "hello");
        doc.update(&mut ui);
        assert_eq!(ui.tree.el(doc.id("a")).layout().width, Len::Px(30.0));
        assert_eq!(ui.tree.text_of(doc.id("t")), Some("hello"));
        doc.set_id(&mut ui, n_id, 25.0);
        doc.set_id(&mut ui, label_id, "world");
        doc.update(&mut ui);
        assert_eq!(ui.tree.el(doc.id("a")).layout().width, Len::Px(50.0));
        assert_eq!(ui.tree.text_of(doc.id("t")), Some("world"));
    }

    #[test]
    fn adopt_with_shared_sheet_keeps_decl_plan_epoch() {
        let host = r#"
let w = $x + 10;
Column #root {
    Box #box { width: w; height: 20; }
}
"#;
        let frag = parse_fragment(
            "component Chip() { Box #c { width: 12; height: 12; } }",
            &Profile { kinds: &["Box"], props: &["width", "height"], max_bytes: 1024, max_nodes: 16 },
            None,
        )
        .unwrap();
        let mut ui = Ui::new(400, 300, 1.0);
        let mut doc = Doc::new(parse(host).unwrap());
        let root = ui.tree.root();
        doc.build(&mut ui, root).unwrap();
        doc.set(&mut ui, "x", 5.0);
        doc.update(&mut ui);
        let epoch_before = doc.plan.epoch;
        assert!(epoch_before > 0);
        // Hold an extra Rc clone so `Rc::make_mut` inside `adopt` reallocates `Sheet`.
        let held = std::rc::Rc::clone(&doc.sheet);
        let a = doc.adopt(&frag, &[], "p:");
        assert!(!std::rc::Rc::ptr_eq(&held, &doc.sheet));
        doc.update(&mut ui);
        assert_eq!(doc.plan.epoch, epoch_before, "adopt must not trigger a DeclPlan rebuild");
        let held2 = std::rc::Rc::clone(&doc.sheet);
        doc.drop_adopted(&a);
        assert!(!std::rc::Rc::ptr_eq(&held2, &doc.sheet));
        doc.update(&mut ui);
        assert_eq!(doc.plan.epoch, epoch_before, "drop_adopted must not trigger a DeclPlan rebuild");
    }
}
