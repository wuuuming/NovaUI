//! The `.nui` text into a `Sheet`: the lexer, the parser, components' expansion, and a
//! fragment parsed under a `Profile` (what a plugin's sheet may say).

use super::*;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum T {
    Ident(String),
    Num(f32, bool),
    Str(String),
    Hash(String),
    Dollar(String),
    At(String),
    Dot(String),
    Sym(char),
}

pub(super) fn lex(src: &str) -> Result<Vec<(T, usize)>, Error> {
    let cs: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let (mut i, mut line) = (0usize, 1usize);
    let ident = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    while i < cs.len() {
        let c = cs[i];
        if c == '\n' {
            line += 1;
            i += 1;
        } else if c.is_whitespace() {
            i += 1;
        } else if c == '/' && cs.get(i + 1) == Some(&'/') {
            while i < cs.len() && cs[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && cs.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < cs.len() && !(cs[i] == '*' && cs[i + 1] == '/') {
                if cs[i] == '\n' {
                    line += 1;
                }
                i += 1;
            }
            i += 2;
        } else if c == '"' {
            let mut s = String::new();
            i += 1;
            while i < cs.len() && cs[i] != '"' {
                if cs[i] == '\\' && i + 1 < cs.len() {
                    i += 1;
                    s.push(match cs[i] {
                        'n' => '\n',
                        't' => '\t',
                        o => o,
                    });
                } else {
                    s.push(cs[i]);
                }
                i += 1;
            }
            i += 1;
            out.push((T::Str(s), line));
        } else if c == '#'
            || c == '$'
            || (c == '@' && cs.get(i + 1).is_some_and(|c| c.is_alphanumeric()))
            || (c == '.' && cs.get(i + 1).is_some_and(|c| c.is_alphabetic()))
        {
            i += 1;
            let st = i;
            // A key's dots separate its parts (`@menu.play`); a trailing dot is not the key's.
            let dot = |i: usize| match c {
                '$' => cs[i] == '.',
                '@' => cs[i] == '.' && cs.get(i + 1).is_some_and(|c| ident(*c)),
                _ => false,
            };
            while i < cs.len() && (ident(cs[i]) || dot(i)) {
                i += 1;
            }
            let s: String = cs[st..i].iter().collect();
            out.push((
                match c {
                    '#' => T::Hash(s),
                    '$' => T::Dollar(s),
                    '@' => T::At(s),
                    _ => T::Dot(s),
                },
                line,
            ));
        } else if c.is_ascii_digit()
            || (c == '-' && cs.get(i + 1).is_some_and(|d| d.is_ascii_digit() || *d == '.'))
            || (c == '.' && cs.get(i + 1).is_some_and(|d| d.is_ascii_digit()))
        {
            let st = i;
            i += 1;
            while i < cs.len() && (cs[i].is_ascii_digit() || cs[i] == '.') {
                i += 1;
            }
            let s: String = cs[st..i].iter().collect();
            let v: f32 = s.parse().map_err(|_| Error::parse(line, format!("bad number {s}")))?;
            let pct = cs.get(i) == Some(&'%');
            if pct {
                i += 1;
            }
            // Units: dip (the unit of every length), ms / s (durations, in seconds).
            let rest: String = cs[i..(i + 3).min(cs.len())].iter().collect();
            let after = |n: usize| cs.get(i + n).is_none_or(|c| !c.is_alphanumeric() && *c != '_');
            let mut v = v;
            if !pct && rest.starts_with("dip") && after(3) {
                i += 3;
            } else if !pct && rest.starts_with("ms") && after(2) {
                i += 2;
                v /= 1000.0;
            } else if !pct && rest.starts_with('s') && after(1) {
                i += 1;
            }
            out.push((T::Num(v, pct), line));
        } else if ident(c) {
            let st = i;
            while i < cs.len() && ident(cs[i]) {
                i += 1;
            }
            let word: String = cs[st..i].iter().collect();
            // A lone '-' is the minus operator.
            if word == "-" {
                out.push((T::Sym('-'), line));
            } else {
                out.push((T::Ident(word), line));
            }
        } else {
            out.push((T::Sym(c), line));
            i += 1;
        }
    }
    Ok(out)
}

// ---- parser ---------------------------------------------------------------------------------

pub(super) struct P {
    t: Vec<(T, usize)>,
    i: usize,
    /// Names declared by `let` / `latch` so far: a bare use of one is an expression.
    dynamic: HashSet<String>,
    calls: u32,
    /// Names may carry fields (`a.b.c`): a condition's, not a sheet's.
    dotted: bool,
    /// How deep the parser is in elements and expressions now (`nest`).
    depth: u32,
}

/// How deep elements and expressions may nest. The parser recurses once per level, and a sheet
/// can come from outside (a plugin's fragment): without a cap, deep enough nesting overflows the
/// stack, which aborts the process.
const MAX_DEPTH: u32 = 64;

impl P {
    pub(super) fn new(t: Vec<(T, usize)>, dotted: bool) -> P {
        P { t, i: 0, dynamic: Default::default(), calls: 0, dotted, depth: 0 }
    }
    /// Runs `f` one level deeper, refusing to go past `MAX_DEPTH`.
    fn nest<R>(&mut self, f: impl FnOnce(&mut Self) -> Result<R, Error>) -> Result<R, Error> {
        if self.depth >= MAX_DEPTH {
            return self.err(format!("nested more than {MAX_DEPTH} deep"));
        }
        self.depth += 1;
        let r = f(self);
        self.depth -= 1;
        r
    }
    pub(super) fn peek(&self) -> Option<&T> {
        self.t.get(self.i).map(|t| &t.0)
    }
    fn line(&self) -> usize {
        self.t.get(self.i.min(self.t.len().saturating_sub(1))).map_or(0, |t| t.1)
    }
    pub(super) fn err<X>(&self, msg: impl Into<String>) -> Result<X, Error> {
        Err(Error::parse(self.line(), msg))
    }
    fn next(&mut self) -> Option<T> {
        let t = self.t.get(self.i).map(|t| t.0.clone());
        self.i += 1;
        t
    }
    fn sym(&mut self, c: char) -> Result<(), Error> {
        match self.next() {
            Some(T::Sym(x)) if x == c => Ok(()),
            o => {
                self.i -= 1;
                self.err(format!("expected '{c}', found {o:?}"))
            }
        }
    }
    fn is_sym(&self, c: char) -> bool {
        matches!(self.peek(), Some(T::Sym(x)) if *x == c)
    }
    fn ident(&mut self) -> Result<String, Error> {
        match self.next() {
            Some(T::Ident(s)) => Ok(s),
            o => {
                self.i -= 1;
                self.err(format!("expected a name, found {o:?}"))
            }
        }
    }

    /// The value a literal token stands for (a number, percentage, string, key, colour, `true`
    /// or `false`); `None` when the token is not a literal.
    fn literal(&self, t: &T) -> Option<Result<Val, Error>> {
        Some(Ok(match t {
            T::Num(v, false) => Val::Num(*v),
            T::Num(v, true) => Val::Pct(*v),
            T::Str(s) => Val::Str(s.clone()),
            T::At(s) => Val::Key(s.clone()),
            T::Hash(h) => match parse_hex(h) {
                Some(c) => Val::Color(c),
                None => return Some(Err(Error::parse(self.line(), format!("bad colour #{h}")))),
            },
            T::Ident(s) if s == "true" => Val::Bool(true),
            T::Ident(s) if s == "false" => Val::Bool(false),
            _ => return None,
        }))
    }

    fn value1(&mut self) -> Result<Val, Error> {
        let t = self.next();
        if let Some(v) = t.as_ref().and_then(|t| self.literal(t)) {
            return v;
        }
        Ok(match t {
            Some(T::Dollar(s)) => Val::Bind(s),
            Some(T::Ident(s)) => Val::Ident(s),
            o => {
                self.i -= 1;
                return self.err(format!("expected a value, found {o:?}"));
            }
        })
    }

    /// Values up to `;` or `}` (several → a list). Each is an expression; a plain literal stays
    /// a literal.
    fn value(&mut self) -> Result<Val, Error> {
        let mut vs = vec![self.item()?];
        while !self.is_sym(';') && !self.is_sym('}') && self.peek().is_some() {
            if self.is_sym(',') {
                self.i += 1;
                continue;
            }
            vs.push(self.item()?);
        }
        Ok(if vs.len() == 1 { vs.pop().unwrap() } else { Val::List(vs) })
    }

    fn item(&mut self) -> Result<Val, Error> {
        let e = self.ex()?;
        Ok(self.lower(e))
    }

    fn lower(&self, e: Ex) -> Val {
        match e {
            Ex::Lit(v) => v,
            Ex::Bind(b) => Val::Bind(b),
            Ex::Name(n) if !self.dynamic.contains(&n) && !n.starts_with("window.") => Val::Ident(n),
            e => Val::Expr(Expr(std::rc::Rc::new(e))),
        }
    }

    fn sym_at(&self, k: usize, c: char) -> bool {
        matches!(self.t.get(self.i + k).map(|t| &t.0), Some(T::Sym(x)) if *x == c)
    }

    pub(super) fn ex(&mut self) -> Result<Ex, Error> {
        self.nest(Self::ex_in)
    }

    fn ex_in(&mut self) -> Result<Ex, Error> {
        let c = self.ex_bin(0)?;
        if self.is_sym('?') {
            self.i += 1;
            let a = self.ex()?;
            self.sym(':')?;
            let b = self.ex()?;
            return Ok(Ex::Tern(Box::new(c), Box::new(a), Box::new(b)));
        }
        Ok(c)
    }

    /// The binary operator at the cursor, its precedence level and its token count.
    fn op(&self) -> Option<(Op, u8, usize)> {
        let two = |a, b| self.sym_at(0, a) && self.sym_at(1, b);
        Some(if two('|', '|') {
            (Op::Or, 0, 2)
        } else if two('&', '&') {
            (Op::And, 1, 2)
        } else if two('=', '=') {
            (Op::Eq, 2, 2)
        } else if two('!', '=') {
            (Op::Ne, 2, 2)
        } else if two('<', '=') {
            (Op::Le, 2, 2)
        } else if two('>', '=') {
            (Op::Ge, 2, 2)
        } else if self.sym_at(0, '<') {
            (Op::Lt, 2, 1)
        } else if self.sym_at(0, '>') {
            (Op::Gt, 2, 1)
        } else if self.sym_at(0, '+') {
            (Op::Add, 3, 1)
        } else if self.sym_at(0, '-') {
            (Op::Sub, 3, 1)
        } else if self.sym_at(0, '*') {
            (Op::Mul, 4, 1)
        } else if self.sym_at(0, '/') {
            (Op::Div, 4, 1)
        } else {
            return None;
        })
    }

    fn ex_bin(&mut self, min: u8) -> Result<Ex, Error> {
        let mut l = self.ex_unary()?;
        while let Some((op, prec, n)) = self.op() {
            if prec < min {
                break;
            }
            self.i += n;
            let r = self.ex_bin(prec + 1)?;
            l = Ex::Bin(op, Box::new(l), Box::new(r));
        }
        Ok(l)
    }

    fn ex_unary(&mut self) -> Result<Ex, Error> {
        if self.sym_at(0, '!') && !self.sym_at(1, '=') {
            self.i += 1;
            return Ok(Ex::Not(Box::new(self.nest(Self::ex_unary)?)));
        }
        if self.sym_at(0, '-') {
            self.i += 1;
            return Ok(Ex::Neg(Box::new(self.nest(Self::ex_unary)?)));
        }
        self.ex_primary()
    }

    fn ex_primary(&mut self) -> Result<Ex, Error> {
        let t = self.next();
        if let Some(v) = t.as_ref().and_then(|t| self.literal(t)) {
            return v.map(Ex::Lit);
        }
        match t {
            Some(T::Dollar(s)) => Ok(Ex::Bind(s)),
            Some(T::Sym('(')) => {
                let e = self.ex()?;
                self.sym(')')?;
                Ok(e)
            }
            Some(T::Ident(s)) => {
                if self.is_sym('(') {
                    self.i += 1;
                    let mut args = Vec::new();
                    while !self.is_sym(')') {
                        if self.peek().is_none() {
                            return self.err(format!("unclosed call to {s}"));
                        }
                        args.push(self.ex()?);
                        if self.is_sym(',') {
                            self.i += 1;
                        }
                    }
                    self.i += 1;
                    self.calls += 1;
                    return Ok(Ex::Call(s, args, self.calls));
                }
                // `window.w`: a name with a field. In a condition (`Cond`) any name may carry
                // fields: `doc.layers.extra`.
                if let Some(T::Dot(f)) = self.peek().cloned() {
                    if s == "window" || s == "unit" {
                        self.i += 1;
                        return Ok(Ex::Name(format!("{s}.{f}")));
                    }
                    if self.dotted {
                        let mut name = s;
                        while let Some(T::Dot(f)) = self.peek().cloned() {
                            self.i += 1;
                            name = format!("{name}.{f}");
                        }
                        return Ok(Ex::Name(name));
                    }
                }
                Ok(Ex::Name(s))
            }
            o => {
                self.i -= 1;
                self.err(format!("expected a value, found {o:?}"))
            }
        }
    }

    fn props_and_children(&mut self, props: &mut Vec<(String, Val)>, children: &mut Vec<Node>) -> Result<(), Error> {
        self.sym('{')?;
        while !self.is_sym('}') {
            if self.peek().is_none() {
                return self.err("unexpected end: missing '}'");
            }
            // `name: value;` or a child element.
            let is_prop = matches!(self.peek(), Some(T::Ident(_)))
                && matches!(self.t.get(self.i + 1).map(|t| &t.0), Some(T::Sym(':')));
            if is_prop {
                let k = self.ident()?;
                self.sym(':')?;
                let v = self.value()?;
                if self.is_sym(';') {
                    self.i += 1;
                }
                props.push((k, v));
            } else {
                children.push(self.node()?);
            }
        }
        self.sym('}')
    }

    fn node(&mut self) -> Result<Node, Error> {
        self.nest(Self::node_in)
    }

    fn node_in(&mut self) -> Result<Node, Error> {
        let line = self.line();
        let kind = self.ident()?;
        let mut n = Node {
            kind,
            id: None,
            classes: Vec::new(),
            args: Vec::new(),
            props: Vec::new(),
            children: Vec::new(),
            line,
        };
        if self.is_sym('(') {
            self.i += 1;
            while !self.is_sym(')') {
                n.args.push(self.value1()?);
                if self.is_sym(',') {
                    self.i += 1;
                }
            }
            self.i += 1;
        }
        // Shorthand content: Text "hello", Icon Play.
        match self.peek() {
            Some(T::Str(_)) if n.kind == "Text" => {
                let v = self.value1()?;
                n.props.push(("text".into(), v));
            }
            Some(T::Dollar(_) | T::At(_)) if n.kind == "Text" => {
                let v = self.value1()?;
                n.props.push(("text".into(), v));
            }
            Some(T::Ident(_)) if n.kind == "Icon" => {
                let v = self.value1()?;
                n.props.push(("icon".into(), v));
            }
            _ => {}
        }
        loop {
            match self.peek() {
                Some(T::Hash(_)) => {
                    if let Some(T::Hash(h)) = self.next() {
                        n.id = Some(h);
                    }
                }
                Some(T::Dot(_)) => {
                    if let Some(T::Dot(c)) = self.next() {
                        n.classes.push(c);
                    }
                }
                _ => break,
            }
        }
        if self.is_sym('{') {
            let (mut props, mut children) = (std::mem::take(&mut n.props), Vec::new());
            self.props_and_children(&mut props, &mut children)?;
            n.props = props;
            n.children = children;
        } else if self.is_sym(';') {
            self.i += 1;
        }
        Ok(n)
    }
}

fn parse_hex(h: &str) -> Option<Color> {
    let v = u32::from_str_radix(h, 16).ok()?;
    match h.len() {
        6 => Some(argb(0xFF00_0000 | v)),
        8 => Some(argb(v)),
        3 => {
            let (r, g, b) = ((v >> 8) & 15, (v >> 4) & 15, v & 15);
            Some(argb(0xFF00_0000 | (r * 17) << 16 | (g * 17) << 8 | (b * 17)))
        }
        _ => None,
    }
}

pub fn parse(src: &str) -> Result<Sheet, Error> {
    parse_tokens(lex(src)?)
}

fn parse_tokens(t: Vec<(T, usize)>) -> Result<Sheet, Error> {
    let mut p = P::new(t, false);
    let mut sheet = Sheet::default();
    while p.peek().is_some() {
        match p.peek() {
            Some(T::Ident(k)) if k == "let" => {
                p.i += 1;
                let name = p.ident()?;
                p.sym('=')?;
                let e = p.ex()?;
                p.sym(';')?;
                p.dynamic.insert(name.clone());
                sheet.decls.push(Decl::Let(name, e));
            }
            Some(T::Ident(k)) if k == "latch" => {
                p.i += 1;
                let name = p.ident()?;
                p.sym('{')?;
                let (mut enter, mut keep) = (None, None);
                while !p.is_sym('}') {
                    let k = p.ident()?;
                    p.sym(':')?;
                    let e = p.ex()?;
                    if p.is_sym(';') {
                        p.i += 1;
                    }
                    match k.as_str() {
                        "enter" => enter = Some(e),
                        "keep" => keep = Some(e),
                        o => return p.err(format!("a latch has enter and keep, not {o}")),
                    }
                }
                p.sym('}')?;
                let (Some(enter), Some(keep)) = (enter, keep) else {
                    return p.err(format!("latch {name} needs enter and keep"));
                };
                p.dynamic.insert(name.clone());
                sheet.decls.push(Decl::Latch(name, enter, keep));
            }
            Some(T::Ident(k)) if k == "token" => {
                p.i += 1;
                let name = p.ident()?;
                p.sym('=')?;
                let v = p.value()?;
                p.sym(';')?;
                sheet.tokens.insert(name, v);
            }
            Some(T::Ident(k)) if k == "style" => {
                p.i += 1;
                let name = p.ident()?;
                let (mut props, mut children) = (Vec::new(), Vec::new());
                p.props_and_children(&mut props, &mut children)?;
                if !children.is_empty() {
                    return p.err("a style has no children");
                }
                sheet.styles.insert(name, props);
            }
            Some(T::Ident(k)) if k == "component" => {
                p.i += 1;
                let name = p.ident()?;
                let mut params = Vec::new();
                if p.is_sym('(') {
                    p.i += 1;
                    while !p.is_sym(')') {
                        params.push(p.ident()?);
                        if p.is_sym(',') {
                            p.i += 1;
                        }
                    }
                    p.i += 1;
                }
                p.sym('{')?;
                let mut body = Vec::new();
                while !p.is_sym('}') {
                    if p.peek().is_none() {
                        return p.err("unexpected end in component");
                    }
                    body.push(p.node()?);
                }
                p.sym('}')?;
                sheet.components.insert(name, Component { params, body });
            }
            _ => {
                let n = p.node()?;
                sheet.roots.push(n);
            }
        }
    }
    expansion(&sheet)?;
    Ok(sheet)
}

/// What one instance of a component makes, nested components expanded.
#[derive(Clone, Copy)]
struct Expanded {
    /// Elements (saturating).
    elements: usize,
    /// Levels of elements, the deepest path.
    depth: u32,
}

/// What one instance of each component makes (`Expanded`). A component that contains itself,
/// directly or through others, is an error, and so is one whose elements nest deeper than
/// `MAX_DEPTH`: building either recurses once per level until the stack overflows.
fn expansion(sheet: &Sheet) -> Result<HashMap<&str, Expanded>, Error> {
    type Done<'s> = HashMap<&'s str, Expanded>;
    /// Its depth is relative; `level` is where its roots stand in the expansion being walked
    /// (1-based), checked on the way down so that the walk itself stays shallow.
    fn comp<'s>(
        sheet: &'s Sheet,
        name: &'s str,
        line: usize,
        level: u32,
        open: &mut Vec<&'s str>,
        done: &mut Done<'s>,
    ) -> Result<Expanded, Error> {
        let e = match done.get(name) {
            Some(&e) => e,
            None => {
                if open.contains(&name) {
                    return Err(Error::parse(line, format!("component {name} contains itself")));
                }
                open.push(name);
                let mut e = Expanded { elements: 0, depth: 0 };
                for b in &sheet.components[name].body {
                    let b = node(sheet, b, level, open, done)?;
                    e.elements = e.elements.saturating_add(b.elements);
                    e.depth = e.depth.max(b.depth);
                }
                open.pop();
                done.insert(name, e);
                e
            }
        };
        too_deep(line, level - 1 + e.depth)?;
        Ok(e)
    }
    fn node<'s>(
        sheet: &'s Sheet,
        n: &'s Node,
        level: u32,
        open: &mut Vec<&'s str>,
        done: &mut Done<'s>,
    ) -> Result<Expanded, Error> {
        too_deep(n.line, level)?;
        let mut e = match sheet.components.get_key_value(&n.kind) {
            Some((name, _)) => comp(sheet, name, n.line, level, open, done)?,
            None => Expanded { elements: 1, depth: 1 },
        };
        // Children of an instance hang under its root, one level down.
        for c in &n.children {
            let c = node(sheet, c, level + 1, open, done)?;
            e.elements = e.elements.saturating_add(c.elements);
            e.depth = e.depth.max(c.depth + 1);
        }
        Ok(e)
    }
    fn too_deep(line: usize, level: u32) -> Result<(), Error> {
        if level > MAX_DEPTH {
            return Err(Error::parse(line, format!("elements nest more than {MAX_DEPTH} deep")));
        }
        Ok(())
    }
    let mut done = Done::default();
    for (name, c) in &sheet.components {
        let line = c.body.first().map_or(0, |b| b.line);
        comp(sheet, name, line, 1, &mut Vec::new(), &mut done)?;
    }
    for n in &sheet.roots {
        node(sheet, n, 1, &mut Vec::new(), &mut done)?;
    }
    Ok(done)
}

// ---- instantiation --------------------------------------------------------------------------

/// What a fragment from outside the app (a plugin's) may say: the element kinds and properties
/// allowed, and its size. The app sets it; the framework enforces it.
pub struct Profile {
    pub kinds: &'static [&'static str],
    pub props: &'static [&'static str],
    pub max_bytes: usize,
    /// Elements one instance of a component makes, the components it names expanded.
    pub max_nodes: usize,
}

/// Parses a fragment: `component` and `style` only (no `let`, `latch`, `token`, no top-level
/// elements, no `window.*`, no calls), every element and property on the profile's list. A
/// fragment is data; anything outside the list is an error with its line.
/// The calls a fragment may make: arithmetic with no state and no clock.
const PURE_CALLS: &[&str] = &[
    "min",
    "max",
    "clamp",
    "pow",
    "exp",
    "ln",
    "sqrt",
    "abs",
    "floor",
    "ceil",
    "round",
    "lerp",
    "smoothstep",
    "smoothstep5",
    "sin",
    "cos",
    "spring",
    "mix",
    "keys",
];

/// A sheet from outside the app (a plugin's), held to `prof`. `keys`: the namespace its
/// `@key` texts resolve in (`@title` reads `ns:title`, the owner's table added with
/// `Strings::add_under` or `replace_under`); `None`: the fragment has no string keys.
pub fn parse_fragment(src: &str, prof: &Profile, keys: Option<&str>) -> Result<Sheet, Error> {
    if src.len() > prof.max_bytes {
        return Err(Error::parse(0, format!("a fragment has at most {} bytes", prof.max_bytes)));
    }
    let mut tokens = lex(src)?;
    if let Some(ns) = keys {
        for (t, _) in &mut tokens {
            if let T::At(k) = t {
                *k = format!("{ns}:{k}");
            }
        }
    }
    let sheet = parse_tokens(tokens)?;
    let keyed = keys.is_some();
    let first = |line: usize, msg: String| Err(Error::parse(line, msg));
    if !sheet.decls.is_empty() {
        return first(0, "a fragment has no let or latch".into());
    }
    if !sheet.tokens.is_empty() {
        return first(0, "a fragment has no token".into());
    }
    if let Some(n) = sheet.roots.first() {
        return first(n.line, "a fragment has only components and styles".into());
    }
    fn val_ok(v: &Val, keyed: bool) -> Result<(), String> {
        fn ex_ok(e: &Ex, keyed: bool) -> Result<(), String> {
            match e {
                Ex::Name(n) if n.starts_with("window.") => Err("a fragment does not read the window".into()),
                // Pure arithmetic only: `tween` keeps state across frames and reads the clock.
                Ex::Call(f, ..) if !PURE_CALLS.contains(&f.as_str()) => Err(format!("a fragment has no call {f}")),
                Ex::Lit(Val::Key(k)) if !keyed => Err(format!("a fragment has no string key @{k}")),
                e => e.children().try_for_each(|a| ex_ok(a, keyed)),
            }
        }
        match v {
            Val::Expr(Expr(e)) => ex_ok(e, keyed),
            // The app's strings are not a fragment's to read: its keys live in its namespace.
            Val::Key(k) if !keyed => Err(format!("a fragment has no string key @{k}")),
            Val::List(l) => l.iter().try_for_each(|v| val_ok(v, keyed)),
            _ => Ok(()),
        }
    }
    // What a press sends is written out: a binding or an expression could name any action.
    fn prop_ok(k: &str, v: &Val, keyed: bool) -> Result<(), String> {
        if k == "on-click" && !matches!(v, Val::Ident(_) | Val::Str(_)) {
            return Err("a fragment's on-click is a name, written out".into());
        }
        val_ok(v, keyed)
    }
    fn walk(n: &Node, prof: &Profile, comps: &HashMap<String, Component>, keyed: bool) -> Result<(), Error> {
        if !prof.kinds.contains(&n.kind.as_str()) && !comps.contains_key(&n.kind) {
            return Err(Error::parse(n.line, format!("element {} is not allowed here", n.kind)));
        }
        for (k, v) in &n.props {
            if !prof.props.contains(&k.as_str()) {
                return Err(Error::parse(n.line, format!("property {k} is not allowed here")));
            }
            prop_ok(k, v, keyed).map_err(|msg| Error::parse(n.line, msg))?;
        }
        n.children.iter().try_for_each(|c| walk(c, prof, comps, keyed))
    }
    for (name, st) in &sheet.styles {
        for (k, v) in st {
            if !prof.props.contains(&k.as_str()) {
                return first(0, format!("property {k} is not allowed here (style {name})"));
            }
            prop_ok(k, v, keyed).map_err(|msg| Error::parse(0, msg))?;
        }
    }
    for c in sheet.components.values() {
        for n in &c.body {
            walk(n, prof, &sheet.components, keyed)?;
        }
    }
    // What an instance makes, not what the source writes: components nest and repeat.
    for (name, e) in expansion(&sheet)? {
        if e.elements > prof.max_nodes {
            return first(0, format!("a fragment has at most {} elements ({name} makes more)", prof.max_nodes));
        }
    }
    Ok(sheet)
}
