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

pub(super) struct Eval<'a> {
    pub(super) sheet: &'a Sheet,
    pub(super) lets: &'a HashMap<String, Val>,
    pub(super) values: &'a HashMap<String, Val>,
    pub(super) tweens: &'a mut HashMap<(u64, u32), Tween>,
    pub(super) win: Win,
    pub(super) now: f64,
    pub(super) site: u64,
    pub(super) tweening: bool,
}

impl Eval<'_> {
    /// A property's value: an expression evaluated, a list's expressions each; anything else
    /// as written.
    pub(super) fn val(&mut self, v: &Val) -> Val {
        match v {
            Val::Expr(Expr(e)) => self.eval(e),
            Val::List(l) => Val::List(
                l.iter()
                    .map(|x| match x {
                        Val::Expr(Expr(e)) => self.eval(e),
                        o => o.clone(),
                    })
                    .collect(),
            ),
            o => o.clone(),
        }
    }

    fn name(&self, n: &str) -> Val {
        match n {
            "window.w" => return Val::Num(self.win.w),
            "window.h" => return Val::Num(self.win.h),
            "window.fullscreen" => return Val::Bool(self.win.fullscreen),
            "window.maximized" => return Val::Bool(self.win.maximized),
            _ => {}
        }
        if let Some(v) = self.lets.get(n) {
            return v.clone();
        }
        let id = Val::Ident(n.to_string());
        if let Some(x) = resolve_num(self.sheet, &id) {
            return Val::Num(x);
        }
        if n != "none" {
            if let Some(c) = resolve_color(self.sheet, &id) {
                return Val::Color(c);
            }
        }
        id
    }

    fn n(&mut self, e: &Ex) -> f32 {
        let v = self.eval(e);
        num(&v, self.sheet)
    }

    pub(super) fn eval(&mut self, e: &Ex) -> Val {
        match e {
            Ex::Lit(v) => v.clone(),
            Ex::Name(n) => self.name(n),
            Ex::Bind(b) => self.values.get(b).cloned().unwrap_or(Val::Num(0.0)),
            Ex::Not(a) => {
                let v = self.eval(a);
                Val::Bool(!truth(&v))
            }
            Ex::Neg(a) => Val::Num(-self.n(a)),
            Ex::Tern(c, a, b) => {
                let c = self.eval(c);
                if truth(&c) {
                    self.eval(a)
                } else {
                    self.eval(b)
                }
            }
            Ex::Bin(op, a, b) => match op {
                Op::Or => {
                    let a = self.eval(a);
                    if truth(&a) {
                        Val::Bool(true)
                    } else {
                        let b = self.eval(b);
                        Val::Bool(truth(&b))
                    }
                }
                Op::And => {
                    let a = self.eval(a);
                    if !truth(&a) {
                        Val::Bool(false)
                    } else {
                        let b = self.eval(b);
                        Val::Bool(truth(&b))
                    }
                }
                Op::Eq | Op::Ne => {
                    let (a, b) = (self.eval(a), self.eval(b));
                    Val::Bool(equal(self.sheet, &a, &b) == (*op == Op::Eq))
                }
                _ => {
                    let (a, b) = (self.n(a), self.n(b));
                    arith(*op, a, b)
                }
            },
            Ex::Call(f, args, site) => self.call(f, args, *site),
        }
    }

    fn call(&mut self, f: &str, args: &[Ex], site: u32) -> Val {
        if f == "mix" {
            // mix(a, b, t): colours or numbers.
            let (a, b) = (args.first().map(|a| self.eval(a)), args.get(1).map(|b| self.eval(b)));
            let t = args.get(2).map_or(0.0, |t| self.n(t));
            return mix(self.sheet, a.as_ref(), b.as_ref(), t);
        }
        if f == "tween" {
            // tween(value, across, duration): the value, eased from where it was over
            // `duration` (smootherstep) each time `across` flips; follows it exactly otherwise.
            // A flip back while it runs retraces the curve from where it stands (the same
            // place and speed, the time it already went left to go back), not a whole
            // `duration` from rest: flipping it fast keeps up with the hand.
            let target = args.first().map_or(0.0, |a| self.n(a));
            let across = args.get(1).map(|a| {
                let v = self.eval(a);
                truth(&v)
            });
            let dur = args.get(2).map_or(0.3, |a| self.n(a)) as f64;
            let key = (self.site, site);
            let now = self.now;
            let t = self.tweens.entry(key).or_insert(Tween {
                across: across.unwrap_or(false),
                from: target,
                t0: now - 10.0,
                out: target,
                running: false,
                goal: target,
                k: 1.0,
            });
            if across.is_some_and(|a| a != t.across) {
                t.across = across.unwrap();
                // Running: back along the curve from its mirror point (same place, same speed).
                let back = if t.running { tween_mirror(t.k) } else { 0.0 };
                t.from = if t.running { t.goal } else { t.out };
                t.t0 = now - f64::from(back) * dur;
                t.running = true;
            }
            let k = if dur > 0.0 { ((now - t.t0) / dur) as f32 } else { 1.0 };
            t.goal = target;
            t.k = k.min(1.0);
            if k >= 1.0 {
                t.running = false;
                t.out = target;
            } else {
                t.out = t.from + (target - t.from) * smootherstep(k);
                self.tweening = true;
            }
            return Val::Num(t.out);
        }
        let v: Vec<f32> = args.iter().map(|a| self.n(a)).collect();
        Val::Num(Math::parse(f).run(v.len(), |i| v.get(i).copied().unwrap_or(0.0)))
    }
}

#[derive(Clone, Copy)]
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
