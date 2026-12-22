//! Expressions evaluated: numbers and comparisons over `Val`s, conditions (`Cond`), and the
//! evaluator with its math functions.

use super::*;

pub(super) fn num(v: &Val, sheet: &Sheet) -> f32 {
    match v {
        Val::Num(n) => *n,
        Val::Pct(n) => *n / 100.0,
        Val::Bool(b) => *b as i32 as f32,
        Val::Str(s) => s.parse().unwrap_or(0.0),
        o => resolve_num(sheet, o).unwrap_or(0.0),
    }
}

pub(super) fn equal(sheet: &Sheet, a: &Val, b: &Val) -> bool {
    if matches!(a, Val::Num(_) | Val::Bool(_)) || matches!(b, Val::Num(_) | Val::Bool(_)) {
        num(a, sheet) == num(b, sheet)
    } else {
        a == b
    }
}

pub(super) fn mix(sheet: &Sheet, a: Option<&Val>, b: Option<&Val>, t: f32) -> Val {
    let t = t.clamp(0.0, 1.0);
    if let (Some(c), Some(d)) = (a.and_then(|v| resolve_color(sheet, v)), b.and_then(|v| resolve_color(sheet, v))) {
        return Val::Color(std::array::from_fn(|i| c[i] + (d[i] - c[i]) * t));
    }
    let n = |v: Option<&Val>| v.map_or(0.0, |v| num(v, sheet));
    Val::Num(n(a) + (n(b) - n(a)) * t)
}

/// What a comparison or arithmetic operator gives on two numbers (a division by 0 is 0). The
/// logical and equality operators are their evaluators' own: false here.
pub(super) fn arith(op: Op, a: f32, b: f32) -> Val {
    match op {
        Op::Lt => Val::Bool(a < b),
        Op::Le => Val::Bool(a <= b),
        Op::Gt => Val::Bool(a > b),
        Op::Ge => Val::Bool(a >= b),
        Op::Add => Val::Num(a + b),
        Op::Sub => Val::Num(a - b),
        Op::Mul => Val::Num(a * b),
        Op::Div => Val::Num(if b == 0.0 { 0.0 } else { a / b }),
        Op::Or | Op::And | Op::Eq | Op::Ne => Val::Bool(false),
    }
}

/// A condition over names an app defines (`item.owner == self && page == "details"`): the
/// expression grammar of `let` (`! && || == != < > <= >= ?:`, literals, names with fields). It
/// reads only what `get` gives it; an unknown name is false. No sheet, window or binding.
#[derive(Clone, Debug)]
pub struct Cond(Ex);

impl Cond {
    pub fn parse(src: &str) -> Result<Cond, Error> {
        let mut p = P::new(lex(src)?, true);
        let e = p.ex()?;
        if p.peek().is_some() {
            return p.err("unexpected text after the condition");
        }
        fn plain(e: &Ex) -> bool {
            !matches!(e, Ex::Bind(_) | Ex::Call(..)) && e.children().all(plain)
        }
        if !plain(&e) {
            return Err(Error::parse(1, "a condition has no bindings or calls"));
        }
        Ok(Cond(e))
    }

    /// The names it reads (an app pushes only these).
    pub fn names(&self) -> Vec<String> {
        fn walk(e: &Ex, out: &mut Vec<String>) {
            match e {
                Ex::Name(n) if !out.contains(n) => out.push(n.clone()),
                // A condition has no calls (`parse`).
                Ex::Call(..) => {}
                e => e.children().for_each(|c| walk(c, out)),
            }
        }
        let mut out = Vec::new();
        walk(&self.0, &mut out);
        out
    }

    pub fn eval(&self, get: &dyn Fn(&str) -> Option<Val>) -> bool {
        fn n(v: &Val) -> f32 {
            match v {
                Val::Num(n) | Val::Pct(n) => *n,
                Val::Bool(b) => *b as i32 as f32,
                Val::Str(s) => s.parse().unwrap_or(0.0),
                _ => 0.0,
            }
        }
        fn ev(e: &Ex, get: &dyn Fn(&str) -> Option<Val>) -> Val {
            match e {
                Ex::Lit(v) => v.clone(),
                Ex::Name(k) => get(k).unwrap_or(Val::Bool(false)),
                Ex::Not(a) => Val::Bool(!truth(&ev(a, get))),
                Ex::Neg(a) => Val::Num(-n(&ev(a, get))),
                Ex::Tern(c, a, b) => {
                    if truth(&ev(c, get)) {
                        ev(a, get)
                    } else {
                        ev(b, get)
                    }
                }
                Ex::Bin(Op::Or, a, b) => Val::Bool(truth(&ev(a, get)) || truth(&ev(b, get))),
                Ex::Bin(Op::And, a, b) => Val::Bool(truth(&ev(a, get)) && truth(&ev(b, get))),
                Ex::Bin(op @ (Op::Eq | Op::Ne), a, b) => {
                    let (a, b) = (ev(a, get), ev(b, get));
                    let eq = match (&a, &b) {
                        (Val::Num(_) | Val::Bool(_), _) | (_, Val::Num(_) | Val::Bool(_)) => n(&a) == n(&b),
                        (Val::Str(x) | Val::Ident(x), Val::Str(y) | Val::Ident(y)) => x == y,
                        _ => a == b,
                    };
                    Val::Bool(eq == (*op == Op::Eq))
                }
                Ex::Bin(op, a, b) => arith(*op, n(&ev(a, get)), n(&ev(b, get))),
                Ex::Bind(_) | Ex::Call(..) => Val::Bool(false),
            }
        }
        truth(&ev(&self.0, get))
    }
}

pub(super) fn truth(v: &Val) -> bool {
    match v {
        Val::Bool(b) => *b,
        Val::Num(n) | Val::Pct(n) => *n != 0.0,
        Val::Str(s) => !s.is_empty(),
        Val::Ident(s) => s != "none",
        _ => true,
    }
}

/// The smoothstep curve over `t` in 0..=1 (`smoothstep(t)` and `keys`' easing).
fn smoothstep(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

fn smootherstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

/// Where on the smootherstep curve a tween turned back at `k` resumes the other way: the point
/// covering what remained (`1 - smootherstep(k)`). The curve is point-symmetric about its middle,
/// so that point is `1 - k`, its speed there the speed it had.
fn tween_mirror(k: f32) -> f32 {
    1.0 - k.clamp(0.0, 1.0)
}

/// Dependencies discovered while compiling an expression or property value.
#[derive(Default)]
pub(super) struct CompileDeps {
    pub(super) decl_slots: Vec<u32>,
    pub(super) bind_ids: Vec<BindId>,
    pub(super) binds: Vec<String>,
    pub(super) window: bool,
    pub(super) tween: bool,
    pub(super) forward_ref: bool,
}

impl CompileDeps {
    pub(super) fn finish(&mut self) {
        self.decl_slots.sort_unstable();
        self.decl_slots.dedup();
        self.bind_ids.sort_unstable_by_key(|b| b.0);
        self.bind_ids.dedup();
        self.binds.sort();
        self.binds.dedup();
    }

    pub(super) fn merge(&mut self, other: Self) {
        self.decl_slots.extend(other.decl_slots);
        self.bind_ids.extend(other.bind_ids);
        self.binds.extend(other.binds);
        self.window |= other.window;
        self.tween |= other.tween;
        self.forward_ref |= other.forward_ref;
    }
}

#[derive(Clone, Copy, Debug)]
enum OpCode {
    Const { dst: u32, idx: u32 },
    ConstNum { dst: u32, val: f32 },
    ConstBool { dst: u32, val: bool },
    WinW { dst: u32 },
    WinH { dst: u32 },
    WinFull { dst: u32 },
    WinMax { dst: u32 },
    DeclSlot { dst: u32, slot: u32 },
    LetLookup { dst: u32, idx: u32 },
    Bind { dst: u32, idx: u32 },
    Not { dst: u32, src: u32 },
    Neg { dst: u32, src: u32 },
    ToBool { dst: u32, src: u32 },
    Arith { dst: u32, op: Op, a: u32, b: u32 },
    Eq { dst: u32, a: u32, b: u32, invert: bool },
    Jump { target: u32 },
    JumpIfFalse { cond: u32, target: u32 },
    JumpIfTrue { cond: u32, target: u32 },
    Math { dst: u32, op: Math, arg_start: u32, arg_len: u32 },
    Mix { dst: u32, arg_start: u32, arg_len: u32 },
    Tween { dst: u32, arg_start: u32, arg_len: u32, call_site: u32 },
}

/// Flat register-machine bytecode compiled from an `Ex` AST.
///
/// Static tokens, numbers and colours are resolved once at compile time, declaration reads lower
/// to dense slot indices (`DeclSlot`), and short-circuit operators (`&&`, `||`, `?:`) lower to
/// explicit forward jumps so untaken branches (including `tween` sites) are skipped.
pub(super) struct CompiledEx {
    ops: Box<[OpCode]>,
    consts: Box<[Val]>,
    binds: Box<[BindId]>,
    /// Fallback table for declarations that reference a name declared at or after themselves:
    /// `(decl_name, fallback_const_idx)`.
    let_names: Box<[(String, u32)]>,
    arg_regs: Box<[u32]>,
    num_regs: u32,
}

pub(super) enum CompiledItem {
    Expr(CompiledEx),
    Static(Val),
}

pub(super) enum CompiledVal {
    Expr(CompiledEx),
    List(Box<[CompiledItem]>),
    Static(Val),
}

pub(super) struct EvalCtx<'a> {
    pub(super) sheet: &'a Sheet,
    pub(super) decl_vals: &'a [Val],
    pub(super) lets: &'a HashMap<String, Val>,
    pub(super) bind_vals: &'a [Option<Val>],
    pub(super) tweens: &'a mut HashMap<(u64, u32), Tween>,
    pub(super) win: Win,
    pub(super) now: f64,
    pub(super) site: u64,
    pub(super) tweening: bool,
}

fn resolve_static_name(sheet: &Sheet, n: &str) -> Val {
    let id = Val::Ident(n.to_string());
    if let Some(x) = resolve_num(sheet, &id) {
        return Val::Num(x);
    }
    if n != "none" {
        if let Some(c) = resolve_color(sheet, &id) {
            return Val::Color(c);
        }
    }
    id
}

fn collect_static_binds(v: &Val, out: &mut Vec<String>) {
    match v {
        Val::Bind(b) => out.push(b.clone()),
        Val::List(l) => l.iter().for_each(|x| collect_static_binds(x, out)),
        _ => {}
    }
}

struct Compiler<'a, 'b> {
    sheet: &'a Sheet,
    visible_decls: &'a HashMap<String, u32>,
    all_decls: Option<&'a HashMap<String, u32>>,
    intern: &'b mut dyn FnMut(&str) -> BindId,
    ops: Vec<OpCode>,
    consts: Vec<Val>,
    binds: Vec<BindId>,
    let_names: Vec<(String, u32)>,
    arg_regs: Vec<u32>,
    num_regs: u32,
    deps: CompileDeps,
}

impl<'a, 'b> Compiler<'a, 'b> {
    fn new(
        sheet: &'a Sheet,
        visible_decls: &'a HashMap<String, u32>,
        all_decls: Option<&'a HashMap<String, u32>>,
        intern: &'b mut dyn FnMut(&str) -> BindId,
    ) -> Self {
        Compiler {
            sheet,
            visible_decls,
            all_decls,
            intern,
            ops: Vec::new(),
            consts: Vec::new(),
            binds: Vec::new(),
            let_names: Vec::new(),
            arg_regs: Vec::new(),
            num_regs: 1,
            deps: CompileDeps::default(),
        }
    }

    fn alloc_reg(&mut self) -> u32 {
        let r = self.num_regs;
        self.num_regs += 1;
        r
    }

    fn push_const(&mut self, v: Val) -> u32 {
        let idx = self.consts.len() as u32;
        self.consts.push(v);
        idx
    }

    fn emit_val(&mut self, dst: u32, v: Val) {
        match v {
            Val::Num(val) => self.ops.push(OpCode::ConstNum { dst, val }),
            Val::Bool(val) => self.ops.push(OpCode::ConstBool { dst, val }),
            other => {
                let idx = self.push_const(other);
                self.ops.push(OpCode::Const { dst, idx });
            }
        }
    }

    fn intern_bind(&mut self, b: &str) -> u32 {
        let bid = (self.intern)(b);
        if let Some(i) = self.binds.iter().position(|&x| x == bid) {
            return i as u32;
        }
        let idx = self.binds.len() as u32;
        self.binds.push(bid);
        self.deps.bind_ids.push(bid);
        self.deps.binds.push(b.to_string());
        idx
    }

    fn compile(&mut self, e: &Ex) -> u32 {
        let r = self.alloc_reg();
        self.compile_into(e, r);
        r
    }

    fn compile_into(&mut self, e: &Ex, dst: u32) {
        match e {
            Ex::Lit(v) => self.emit_val(dst, v.clone()),
            Ex::Name(n) => match n.as_str() {
                "window.w" => {
                    self.deps.window = true;
                    self.ops.push(OpCode::WinW { dst });
                }
                "window.h" => {
                    self.deps.window = true;
                    self.ops.push(OpCode::WinH { dst });
                }
                "window.fullscreen" => {
                    self.deps.window = true;
                    self.ops.push(OpCode::WinFull { dst });
                }
                "window.maximized" => {
                    self.deps.window = true;
                    self.ops.push(OpCode::WinMax { dst });
                }
                _ => {
                    if let Some(&slot) = self.visible_decls.get(n) {
                        self.deps.decl_slots.push(slot);
                        self.ops.push(OpCode::DeclSlot { dst, slot });
                    } else if self.all_decls.is_some_and(|all| all.contains_key(n)) {
                        let fb = self.push_const(resolve_static_name(self.sheet, n));
                        let idx = self.let_names.len() as u32;
                        self.let_names.push((n.clone(), fb));
                        self.deps.forward_ref = true;
                        self.ops.push(OpCode::LetLookup { dst, idx });
                    } else {
                        let resolved = resolve_static_name(self.sheet, n);
                        self.emit_val(dst, resolved);
                    }
                }
            },
            Ex::Bind(b) => {
                let idx = self.intern_bind(b);
                self.ops.push(OpCode::Bind { dst, idx });
            }
            Ex::Not(a) => {
                let src = self.compile(a);
                self.ops.push(OpCode::Not { dst, src });
            }
            Ex::Neg(a) => {
                let src = self.compile(a);
                self.ops.push(OpCode::Neg { dst, src });
            }
            Ex::Tern(c, a, b) => {
                let cond = self.compile(c);
                let j_else = self.ops.len();
                self.ops.push(OpCode::JumpIfFalse { cond, target: 0 });
                self.compile_into(a, dst);
                let j_end = self.ops.len();
                self.ops.push(OpCode::Jump { target: 0 });
                let else_pc = self.ops.len() as u32;
                self.ops[j_else] = OpCode::JumpIfFalse { cond, target: else_pc };
                self.compile_into(b, dst);
                let end_pc = self.ops.len() as u32;
                self.ops[j_end] = OpCode::Jump { target: end_pc };
            }
            Ex::Bin(Op::Or, a, b) => {
                let ra = self.compile(a);
                self.ops.push(OpCode::ToBool { dst, src: ra });
                let j_end = self.ops.len();
                self.ops.push(OpCode::JumpIfTrue { cond: dst, target: 0 });
                let rb = self.compile(b);
                self.ops.push(OpCode::ToBool { dst, src: rb });
                let end_pc = self.ops.len() as u32;
                self.ops[j_end] = OpCode::JumpIfTrue { cond: dst, target: end_pc };
            }
            Ex::Bin(Op::And, a, b) => {
                let ra = self.compile(a);
                self.ops.push(OpCode::ToBool { dst, src: ra });
                let j_end = self.ops.len();
                self.ops.push(OpCode::JumpIfFalse { cond: dst, target: 0 });
                let rb = self.compile(b);
                self.ops.push(OpCode::ToBool { dst, src: rb });
                let end_pc = self.ops.len() as u32;
                self.ops[j_end] = OpCode::JumpIfFalse { cond: dst, target: end_pc };
            }
            Ex::Bin(op @ (Op::Eq | Op::Ne), a, b) => {
                let ra = self.compile(a);
                let rb = self.compile(b);
                self.ops.push(OpCode::Eq { dst, a: ra, b: rb, invert: *op == Op::Ne });
            }
            Ex::Bin(op, a, b) => {
                let ra = self.compile(a);
                let rb = self.compile(b);
                self.ops.push(OpCode::Arith { dst, op: *op, a: ra, b: rb });
            }
            Ex::Call(f, args, site) => {
                if f == "mix" {
                    let arg_list: Vec<u32> = args.iter().take(3).map(|a| self.compile(a)).collect();
                    let arg_start = self.arg_regs.len() as u32;
                    let arg_len = arg_list.len() as u32;
                    self.arg_regs.extend_from_slice(&arg_list);
                    self.ops.push(OpCode::Mix { dst, arg_start, arg_len });
                } else if f == "tween" {
                    self.deps.tween = true;
                    let arg_list: Vec<u32> = args.iter().take(3).map(|a| self.compile(a)).collect();
                    let arg_start = self.arg_regs.len() as u32;
                    let arg_len = arg_list.len() as u32;
                    self.arg_regs.extend_from_slice(&arg_list);
                    self.ops.push(OpCode::Tween { dst, arg_start, arg_len, call_site: *site });
                } else {
                    let arg_list: Vec<u32> = args.iter().map(|a| self.compile(a)).collect();
                    let arg_start = self.arg_regs.len() as u32;
                    let arg_len = arg_list.len() as u32;
                    self.arg_regs.extend_from_slice(&arg_list);
                    self.ops.push(OpCode::Math { dst, op: Math::parse(f), arg_start, arg_len });
                }
            }
        }
    }

    fn finish(mut self) -> (CompiledEx, CompileDeps) {
        self.deps.finish();
        (
            CompiledEx {
                ops: self.ops.into_boxed_slice(),
                consts: self.consts.into_boxed_slice(),
                binds: self.binds.into_boxed_slice(),
                let_names: self.let_names.into_boxed_slice(),
                arg_regs: self.arg_regs.into_boxed_slice(),
                num_regs: self.num_regs,
            },
            self.deps,
        )
    }
}

impl CompiledEx {
    pub(super) fn compile(
        sheet: &Sheet,
        visible_decls: &HashMap<String, u32>,
        all_decls: Option<&HashMap<String, u32>>,
        e: &Ex,
        intern: &mut dyn FnMut(&str) -> BindId,
    ) -> (Self, CompileDeps) {
        let mut c = Compiler::new(sheet, visible_decls, all_decls, intern);
        c.compile_into(e, 0);
        c.finish()
    }

    pub(super) fn eval(&self, ctx: &mut EvalCtx<'_>, regs: &mut Vec<Val>) -> Val {
        let needed = self.num_regs as usize;
        if regs.len() < needed {
            regs.resize(needed, Val::Num(0.0));
        }
        let mut pc = 0usize;
        while pc < self.ops.len() {
            match self.ops[pc] {
                OpCode::Const { dst, idx } => {
                    regs[dst as usize] = self.consts[idx as usize].clone();
                }
                OpCode::ConstNum { dst, val } => {
                    regs[dst as usize] = Val::Num(val);
                }
                OpCode::ConstBool { dst, val } => {
                    regs[dst as usize] = Val::Bool(val);
                }
                OpCode::WinW { dst } => {
                    regs[dst as usize] = Val::Num(ctx.win.w);
                }
                OpCode::WinH { dst } => {
                    regs[dst as usize] = Val::Num(ctx.win.h);
                }
                OpCode::WinFull { dst } => {
                    regs[dst as usize] = Val::Bool(ctx.win.fullscreen);
                }
                OpCode::WinMax { dst } => {
                    regs[dst as usize] = Val::Bool(ctx.win.maximized);
                }
                OpCode::DeclSlot { dst, slot } => {
                    regs[dst as usize] = ctx.decl_vals.get(slot as usize).cloned().unwrap_or(Val::Num(0.0));
                }
                OpCode::LetLookup { dst, idx } => {
                    let (ref name, fb) = self.let_names[idx as usize];
                    regs[dst as usize] =
                        ctx.lets.get(name).cloned().unwrap_or_else(|| self.consts[fb as usize].clone());
                }
                OpCode::Bind { dst, idx } => {
                    let bid = self.binds[idx as usize];
                    regs[dst as usize] =
                        ctx.bind_vals.get(bid.0 as usize).and_then(Clone::clone).unwrap_or(Val::Num(0.0));
                }
                OpCode::Not { dst, src } => {
                    regs[dst as usize] = Val::Bool(!truth(&regs[src as usize]));
                }
                OpCode::Neg { dst, src } => {
                    regs[dst as usize] = Val::Num(-num(&regs[src as usize], ctx.sheet));
                }
                OpCode::ToBool { dst, src } => {
                    regs[dst as usize] = Val::Bool(truth(&regs[src as usize]));
                }
                OpCode::Arith { dst, op, a, b } => {
                    let a = num(&regs[a as usize], ctx.sheet);
                    let b = num(&regs[b as usize], ctx.sheet);
                    regs[dst as usize] = arith(op, a, b);
                }
                OpCode::Eq { dst, a, b, invert } => {
                    let eq = equal(ctx.sheet, &regs[a as usize], &regs[b as usize]);
                    regs[dst as usize] = Val::Bool(eq ^ invert);
                }
                OpCode::Jump { target } => {
                    pc = target as usize;
                    continue;
                }
                OpCode::JumpIfFalse { cond, target } => {
                    if !truth(&regs[cond as usize]) {
                        pc = target as usize;
                        continue;
                    }
                }
                OpCode::JumpIfTrue { cond, target } => {
                    if truth(&regs[cond as usize]) {
                        pc = target as usize;
                        continue;
                    }
                }
                OpCode::Math { dst, op, arg_start, arg_len } => {
                    let start = arg_start as usize;
                    let args = &self.arg_regs[start..start + arg_len as usize];
                    let out = op.run(args.len(), |i| args.get(i).map_or(0.0, |&r| num(&regs[r as usize], ctx.sheet)));
                    regs[dst as usize] = Val::Num(out);
                }
                OpCode::Mix { dst, arg_start, arg_len } => {
                    let start = arg_start as usize;
                    let args = &self.arg_regs[start..start + arg_len as usize];
                    let a = args.first().map(|&r| &regs[r as usize]);
                    let b = args.get(1).map(|&r| &regs[r as usize]);
                    let t = args.get(2).map_or(0.0, |&r| num(&regs[r as usize], ctx.sheet));
                    regs[dst as usize] = mix(ctx.sheet, a, b, t);
                }
                OpCode::Tween { dst, arg_start, arg_len, call_site } => {
                    // tween(value, across, duration): the value, eased from where it was over
                    // `duration` (smootherstep) each time `across` flips; follows it exactly
                    // otherwise. A flip back while it runs retraces the curve from where it stands
                    // (the same place and speed, the time it already went left to go back), not a
                    // whole `duration` from rest: flipping it fast keeps up with the hand.
                    let start = arg_start as usize;
                    let args = &self.arg_regs[start..start + arg_len as usize];
                    let target = args.first().map_or(0.0, |&r| num(&regs[r as usize], ctx.sheet));
                    let across = args.get(1).map(|&r| truth(&regs[r as usize]));
                    let dur = args.get(2).map_or(0.3, |&r| num(&regs[r as usize], ctx.sheet)) as f64;
                    let key = (ctx.site, call_site);
                    let now = ctx.now;
                    let t = ctx.tweens.entry(key).or_insert(Tween {
                        across: across.unwrap_or(false),
                        from: target,
                        t0: f64::NEG_INFINITY,
                        out: target,
                        running: false,
                        goal: target,
                        k: 1.0,
                    });
                    if across.is_some_and(|a| a != t.across) {
                        t.across = across.unwrap();
                        let still_running = if t.running && dur > 0.0 {
                            let cur_k = ((now - t.t0) / dur) as f32;
                            if cur_k.is_finite() && cur_k < 1.0 {
                                t.k = cur_k;
                                true
                            } else {
                                t.running = false;
                                t.out = t.goal;
                                false
                            }
                        } else {
                            false
                        };
                        let back = if still_running { tween_mirror(t.k) } else { 0.0 };
                        t.from = if still_running { t.goal } else { t.out };
                        t.t0 = now - f64::from(back) * dur;
                        t.running = true;
                    }
                    if t.running {
                        let k = if dur > 0.0 { ((now - t.t0) / dur) as f32 } else { 1.0 };
                        t.goal = target;
                        t.k = k.min(1.0);
                        if !k.is_finite() || k >= 1.0 {
                            t.running = false;
                            t.out = target;
                        } else {
                            t.out = t.from + (target - t.from) * smootherstep(k);
                            ctx.tweening = true;
                        }
                    } else {
                        t.goal = target;
                        t.k = 1.0;
                        t.out = target;
                    }
                    regs[dst as usize] = Val::Num(t.out);
                }
            }
            pc += 1;
        }
        std::mem::replace(&mut regs[0], Val::Num(0.0))
    }
}

impl CompiledVal {
    pub(super) fn compile(
        sheet: &Sheet,
        visible_decls: &HashMap<String, u32>,
        v: &Val,
        intern: &mut dyn FnMut(&str) -> BindId,
    ) -> (Self, CompileDeps) {
        match v {
            Val::Expr(Expr(e)) => {
                let (code, deps) = CompiledEx::compile(sheet, visible_decls, None, e, intern);
                (CompiledVal::Expr(code), deps)
            }
            Val::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                let mut deps = CompileDeps::default();
                for item in items {
                    match item {
                        Val::Expr(Expr(e)) => {
                            let (code, d) = CompiledEx::compile(sheet, visible_decls, None, e, intern);
                            deps.merge(d);
                            out.push(CompiledItem::Expr(code));
                        }
                        other => {
                            let mut names = Vec::new();
                            collect_static_binds(other, &mut names);
                            for b in names {
                                deps.bind_ids.push(intern(&b));
                                deps.binds.push(b);
                            }
                            out.push(CompiledItem::Static(other.clone()));
                        }
                    }
                }
                deps.finish();
                (CompiledVal::List(out.into_boxed_slice()), deps)
            }
            other => {
                let mut deps = CompileDeps::default();
                let mut names = Vec::new();
                collect_static_binds(other, &mut names);
                for b in names {
                    deps.bind_ids.push(intern(&b));
                    deps.binds.push(b);
                }
                deps.finish();
                (CompiledVal::Static(other.clone()), deps)
            }
        }
    }

    pub(super) fn eval(&self, ctx: &mut EvalCtx<'_>, regs: &mut Vec<Val>) -> Val {
        match self {
            CompiledVal::Expr(code) => code.eval(ctx, regs),
            CompiledVal::List(items) => Val::List(
                items
                    .iter()
                    .map(|it| match it {
                        CompiledItem::Expr(code) => code.eval(ctx, regs),
                        CompiledItem::Static(v) => v.clone(),
                    })
                    .collect(),
            ),
            CompiledVal::Static(v) => v.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Math {
    Min,
    Max,
    Clamp,
    Pow,
    Exp,
    Ln,
    Sqrt,
    Abs,
    Floor,
    Ceil,
    Round,
    Lerp,
    Smoothstep,
    Smoothstep5,
    Keys,
    Sin,
    Cos,
    Spring,
    Unknown,
}
impl Math {
    pub(super) fn parse(name: &str) -> Self {
        match name {
            "min" => Self::Min,
            "max" => Self::Max,
            "clamp" => Self::Clamp,
            "pow" => Self::Pow,
            "exp" => Self::Exp,
            "ln" => Self::Ln,
            "sqrt" => Self::Sqrt,
            "abs" => Self::Abs,
            "floor" => Self::Floor,
            "ceil" => Self::Ceil,
            "round" => Self::Round,
            "lerp" => Self::Lerp,
            "smoothstep" => Self::Smoothstep,
            "smoothstep5" => Self::Smoothstep5,
            "keys" => Self::Keys,
            "sin" => Self::Sin,
            "cos" => Self::Cos,
            "spring" => Self::Spring,
            _ => Self::Unknown,
        }
    }
    pub(super) fn run(self, len: usize, a: impl Fn(usize) -> f32) -> f32 {
        match self {
            Self::Min => (0..len).map(&a).fold(f32::INFINITY, f32::min),
            Self::Max => (0..len).map(&a).fold(f32::NEG_INFINITY, f32::max),
            Self::Clamp => a(0).max(a(1)).min(a(2).max(a(1))),
            Self::Pow => a(0).max(0.0).powf(a(1)),
            Self::Exp => a(0).exp(),
            Self::Ln => a(0).max(1e-30).ln(),
            Self::Sqrt => a(0).max(0.0).sqrt(),
            Self::Abs => a(0).abs(),
            Self::Floor => a(0).floor(),
            Self::Ceil => a(0).ceil(),
            Self::Round => a(0).round(),
            Self::Lerp => a(0) + (a(1) - a(0)) * a(2),
            Self::Smoothstep => smoothstep(a(0).clamp(0.0, 1.0)),
            Self::Smoothstep5 => smootherstep(a(0)),
            // keys(x, at0, v0, at1, v1, …): keyframes on x (stops in order): the first value
            // before the first stop, the last after the last, eased (smoothstep) between.
            Self::Keys => {
                let pairs = len.saturating_sub(1) / 2;
                let x = a(0);
                let stop = |i: usize| (a(2 * i + 1), a(2 * i + 2));
                if pairs == 0 {
                    0.0
                } else if x <= stop(0).0 {
                    stop(0).1
                } else {
                    let k = (1..pairs).find(|&i| x < stop(i).0);
                    match k {
                        None => stop(pairs - 1).1,
                        Some(i) => {
                            let ((x0, v0), (x1, v1)) = (stop(i - 1), stop(i));
                            let t = if x1 > x0 { ((x - x0) / (x1 - x0)).clamp(0.0, 1.0) } else { 1.0 };
                            v0 + (v1 - v0) * smoothstep(t)
                        }
                    }
                }
            }
            Self::Sin => a(0).sin(),
            Self::Cos => a(0).cos(),
            // spring(t, frequency, damping): a damped spring's step from 0 to 1 at time t (0
            // before 0): damping 1 settles without overshoot, less overshoots and rings.
            Self::Spring => {
                let (t, f, z) = (a(0), a(1).max(0.0), a(2).clamp(0.0, 1.0));
                if t <= 0.0 {
                    0.0
                } else {
                    let w = std::f32::consts::TAU * f;
                    let decay = (-z * w * t).exp();
                    if z >= 1.0 {
                        1.0 - decay * (1.0 + w * t)
                    } else {
                        let wd = w * (1.0 - z * z).sqrt();
                        1.0 - decay * ((wd * t).cos() + z * w / wd * (wd * t).sin())
                    }
                }
            }
            Self::Unknown => 0.0,
        }
    }
}
