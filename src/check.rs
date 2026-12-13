//! Xir's own checks, run before any LLVM work: names, types, mutability,
//! control flow, literal ranges, builtins, async inference and `sync` assertions.

use crate::ast::*;
use crate::diag::{Diags, Span};
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FnSig {
    pub params: Vec<Ty>,
    pub ret: Ty,
    pub ext: bool,
    /// May suspend: lowered to a coroutine taking the task handle.
    pub is_async: bool,
    /// Parameter indices whose buffers may flow to the return value (filled by regions).
    pub ret_alias: Vec<usize>,
}

pub type Sigs = HashMap<String, FnSig>;

/// What a `use`d module exports. The slot table indexes `funcs` by name.
#[derive(Clone, Debug, Default)]
pub struct Iface {
    pub funcs: Sigs,
}

impl Iface {
    /// Stable text form; a replacement module must produce the same one.
    pub fn signature(&self) -> String {
        let mut names: Vec<&String> = self.funcs.keys().collect();
        names.sort();
        names
            .iter()
            .map(|n| {
                let s = &self.funcs[*n];
                let ps: Vec<String> = s.params.iter().map(|p| p.to_string()).collect();
                format!(
                    "{n}({})->{} async={} alias={:?}",
                    ps.join(","),
                    s.ret,
                    s.is_async,
                    s.ret_alias
                )
            })
            .collect::<Vec<_>>()
            .join(";")
    }
}

pub const BUILTINS: &[&str] = &[
    "len",
    "buf",
    "copy",
    "print",
    "println",
    "sleep_ms",
    "yield_now",
    "now_ns",
    "read_file",
    "write_file",
    "wait",
    "is_err",
    "val",
    "err",
    "ok",
    "fail",
    "sort",
    "sum",
    "count",
    "find",
    "edit_distance",
];

/// Builtins that suspend the calling task.
pub fn builtin_suspends(name: &str) -> bool {
    matches!(
        name,
        "sleep_ms" | "yield_now" | "read_file" | "write_file" | "wait"
    )
}

struct Var {
    id: VarId,
    ty: Ty,
    mutable: bool,
}

/// Something in a function body that may make it suspend.
#[derive(Clone)]
enum Suspender {
    Builtin(Span),
    Spawn(Span),
    Module(Span, String, String),
    Call(Span, String),
}

struct Checker<'a> {
    sigs: &'a Sigs,
    ifaces: &'a HashMap<String, Iface>,
    uses: &'a [(String, Span)],
    diags: &'a mut Diags,
    scopes: Vec<HashMap<String, Var>>,
    next_id: VarId,
    loop_depth: u32,
    ret: Ty,
    suspenders: Vec<Suspender>,
}

pub fn check(
    m: &mut Module,
    ifaces: &HashMap<String, Iface>,
    is_module: bool,
    diags: &mut Diags,
) -> Sigs {
    if is_module {
        for (u, span) in &m.uses {
            diags.err(
                *span,
                "E0902",
                format!("module cannot `use {u}`; only the main module uses modules"),
            );
        }
    }
    for (u, span) in &m.uses {
        if !ifaces.contains_key(u) {
            diags.err(
                *span,
                "E0903",
                format!("module `{u}` not found (expected {u}.xr next to the main file)"),
            );
        }
    }
    let mut sigs = Sigs::new();
    for f in &m.funcs {
        if f.name.starts_with("xir_") || BUILTINS.contains(&f.name.as_str()) {
            diags.err(f.span, "E0207", format!("name `{}` is reserved", f.name));
        }
        if sigs.contains_key(&f.name) {
            diags.err(f.span, "E0203", format!("duplicate function `{}`", f.name));
            continue;
        }
        let ext = f.body.is_none();
        for p in &f.params {
            check_slot_ty(&p.ty, p.span, ext, diags);
        }
        if f.ret != Ty::Unit {
            check_slot_ty(&f.ret, f.span, ext, diags);
        }
        let sig = FnSig {
            params: f.params.iter().map(|p| p.ty.clone()).collect(),
            ret: f.ret.clone(),
            ext,
            is_async: false,
            ret_alias: Vec::new(),
        };
        sigs.insert(f.name.clone(), sig);
    }
    if let Some(f) = m.funcs.iter().find(|f| f.name == "main") {
        let ok_ret = matches!(f.ret, Ty::Unit) || f.ret == I32;
        if !f.params.is_empty() || !ok_ret || f.body.is_none() {
            diags.err(
                f.span,
                "E0219",
                "main must be `fn main()` or `fn main() -> i32`",
            );
        }
    }
    let mut suspenders: HashMap<String, Vec<Suspender>> = HashMap::new();
    for f in &mut m.funcs {
        let Some(body) = f.body.as_mut() else {
            continue;
        };
        let mut c = Checker {
            sigs: &sigs,
            ifaces,
            uses: &m.uses,
            diags,
            scopes: vec![HashMap::new()],
            next_id: 0,
            loop_depth: 0,
            ret: f.ret.clone(),
            suspenders: Vec::new(),
        };
        for p in &mut f.params {
            if c.scopes[0].contains_key(&p.name) {
                c.diags
                    .err(p.span, "E0203", format!("duplicate parameter `{}`", p.name));
            }
            p.id = c.fresh();
            c.scopes[0].insert(
                p.name.clone(),
                Var {
                    id: p.id,
                    ty: p.ty.clone(),
                    mutable: false,
                },
            );
        }
        c.block(body, false);
        suspenders.insert(f.name.clone(), std::mem::take(&mut c.suspenders));
        if f.ret != Ty::Unit && !terminates(body) {
            diags.err(
                f.span,
                "E0212",
                format!("function `{}` can reach its end without `ret`", f.name),
            );
        }
    }
    infer_async(m, &mut sigs, &suspenders, ifaces, diags);
    sigs
}

/// Parameter and return types. Tasks never leave their scope; `ext fn` is C ABI scalars only.
fn check_slot_ty(t: &Ty, span: Span, ext: bool, diags: &mut Diags) {
    if t.has_task() {
        diags.err(span, "E0602", format!("`{t}` cannot be a parameter or return type: task handles stay in the scope that spawned them"));
    } else if matches!(t, Ty::Array(..)) {
        diags.err(
            span,
            "E0215",
            format!("array type `{t}` cannot be a parameter or return type; use buf[T]"),
        );
    } else if ext && !t.is_scalar() {
        diags.err(
            span,
            "E0215",
            format!("`ext fn` takes and returns scalars only, found `{t}`"),
        );
    }
}

/// A function is async if it suspends directly or calls something async. `sync fn` asserts it is not.
fn infer_async(
    m: &Module,
    sigs: &mut Sigs,
    susp: &HashMap<String, Vec<Suspender>>,
    ifaces: &HashMap<String, Iface>,
    diags: &mut Diags,
) {
    let direct = |s: &Suspender| match s {
        Suspender::Builtin(_) | Suspender::Spawn(_) => true,
        Suspender::Module(_, m, f) => ifaces
            .get(m)
            .and_then(|i| i.funcs.get(f))
            .is_some_and(|s| s.is_async),
        Suspender::Call(..) => false,
    };
    loop {
        let mut changed = false;
        for (name, list) in susp {
            if sigs[name].is_async {
                continue;
            }
            let is = list.iter().any(|s| {
                direct(s)
                    || matches!(s, Suspender::Call(_, c) if sigs.get(c).is_some_and(|g| g.is_async))
            });
            if is {
                sigs.get_mut(name).unwrap().is_async = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for f in &m.funcs {
        if f.sync_decl && sigs[&f.name].is_async {
            let first = susp[&f.name].iter().find(|s| {
                direct(s)
                    || matches!(s, Suspender::Call(_, c) if sigs.get(c).is_some_and(|g| g.is_async))
            });
            let (span, what) = match first {
                Some(Suspender::Builtin(s)) => (*s, "a suspending builtin".to_string()),
                Some(Suspender::Spawn(s)) => {
                    (*s, "`spawn` (the scope joins its tasks)".to_string())
                }
                Some(Suspender::Module(s, m, g)) => (*s, format!("async `{m}.{g}`")),
                Some(Suspender::Call(s, c)) => (*s, format!("async `{c}`")),
                None => (f.span, "a suspending call".to_string()),
            };
            diags.err(span, "E0701", format!("`sync fn {}` calls {what}", f.name));
        }
    }
}

fn compatible(a: &Ty, b: &Ty) -> bool {
    a.is_err() || b.is_err() || a == b
}

fn untyped_lit(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Int(_, None) | ExprKind::Float(_, None) => true,
        ExprKind::Unary(UnOp::Neg, inner) => untyped_lit(inner),
        _ => false,
    }
}

fn terminates(b: &Block) -> bool {
    b.stmts.iter().any(stmt_terminates)
}

fn stmt_terminates(s: &Stmt) -> bool {
    match &s.kind {
        StmtKind::Ret(_) => true,
        StmtKind::Block(b) => terminates(b),
        StmtKind::If {
            then, els: Some(e), ..
        } => terminates(then) && terminates(e),
        StmtKind::While { cond, body, .. } => {
            matches!(cond.kind, ExprKind::Bool(true)) && !has_break(body)
        }
        _ => false,
    }
}

fn has_break(b: &Block) -> bool {
    b.stmts.iter().any(|s| match &s.kind {
        StmtKind::Break => true,
        StmtKind::Block(b) => has_break(b),
        StmtKind::If { then, els, .. } => has_break(then) || els.as_ref().is_some_and(has_break),
        _ => false,
    })
}

impl Checker<'_> {
    fn fresh(&mut self) -> VarId {
        self.next_id += 1;
        self.next_id
    }

    fn lookup(&self, name: &str) -> Option<&Var> {
        self.scopes.iter().rev().find_map(|s| s.get(name))
    }

    fn block(&mut self, b: &mut Block, new_scope: bool) {
        if new_scope {
            self.scopes.push(HashMap::new());
        }
        for s in &mut b.stmts {
            self.stmt(s);
        }
        if new_scope {
            self.scopes.pop();
        }
    }

    fn mismatch(&mut self, span: Span, want: &Ty, got: &Ty) {
        if !compatible(want, got) {
            self.diags
                .err(span, "E0204", format!("expected `{want}`, found `{got}`"));
        }
    }

    fn stmt(&mut self, s: &mut Stmt) {
        match &mut s.kind {
            StmtKind::Let {
                name,
                id,
                mutable,
                ty,
                init,
            } => {
                if let Some(t) = ty.as_ref() {
                    self.valid_ty(t, init.span);
                }
                let t = self.expr(init, ty.as_ref());
                let decl = match ty {
                    Some(declared) => {
                        let d = declared.clone();
                        self.mismatch(init.span, &d, &t);
                        d
                    }
                    None => t,
                };
                if decl == Ty::Unit {
                    self.diags
                        .err(init.span, "E0204", "cannot bind a unit value");
                }
                *id = self.fresh();
                let v = Var {
                    id: *id,
                    ty: decl,
                    mutable: *mutable,
                };
                self.scopes.last_mut().unwrap().insert(name.clone(), v);
            }
            StmtKind::Assign { target, value } => {
                let tt = self.expr(target, None);
                if let ExprKind::Index(base, _) = &target.kind
                    && base.ty == Ty::Str
                {
                    self.diags.err(target.span, "E0222", "`str` is immutable");
                }
                let root = place_root(target).map(str::to_string);
                match &root {
                    None => self
                        .diags
                        .err(target.span, "E0104", "invalid assignment target"),
                    Some(r) => {
                        if let Some(v) = self.lookup(r)
                            && !v.mutable
                        {
                            self.diags.err(
                                target.span,
                                "E0208",
                                format!("cannot assign to immutable `{r}`"),
                            );
                        }
                    }
                }
                let vt = self.expr(value, Some(&tt));
                self.mismatch(value.span, &tt, &vt);
            }
            StmtKind::If { cond, then, els } => {
                self.cond(cond);
                self.block(then, true);
                if let Some(e) = els {
                    self.block(e, true);
                }
            }
            StmtKind::While { cond, body, .. } => {
                self.cond(cond);
                self.loop_depth += 1;
                self.block(body, true);
                self.loop_depth -= 1;
            }
            StmtKind::Break | StmtKind::Continue => {
                if self.loop_depth == 0 {
                    self.diags
                        .err(s.span, "E0211", "`break`/`continue` outside of `while`");
                }
            }
            StmtKind::Ret(v) => {
                let ret = self.ret.clone();
                match (v, &ret) {
                    (None, Ty::Unit) => {}
                    (None, t) => self.diags.err(
                        s.span,
                        "E0213",
                        format!("`ret` needs a value of type `{t}`"),
                    ),
                    (Some(e), Ty::Unit) => {
                        self.expr(e, None);
                        self.diags
                            .err(e.span, "E0213", "unit function cannot return a value");
                    }
                    (Some(e), t) => {
                        let et = self.expr(e, Some(t));
                        self.mismatch(e.span, t, &et);
                    }
                }
            }
            StmtKind::Expr(e) => {
                self.expr(e, None);
                if !matches!(
                    e.kind,
                    ExprKind::Call(..) | ExprKind::Spawn(_) | ExprKind::Try(_)
                ) {
                    self.diags
                        .err(e.span, "E0214", "expression result is unused");
                }
            }
            StmtKind::Block(b) => self.block(b, true),
        }
    }

    /// Element and wrapper rules for declared types.
    fn valid_ty(&mut self, t: &Ty, span: Span) {
        match t {
            Ty::Buf(e) if !e.is_scalar() => self.diags.err(
                span,
                "E0215",
                format!("buf elements must be scalars, found `{e}`"),
            ),
            Ty::Array(e, _) if !e.is_plain() => self.diags.err(
                span,
                "E0215",
                format!("array elements must be scalars or arrays, found `{e}`"),
            ),
            Ty::Res(e) if matches!(**e, Ty::Unit | Ty::Res(_)) || e.has_task() => {
                self.diags
                    .err(span, "E0215", format!("invalid res payload `{e}`"))
            }
            Ty::Task(e) if e.has_task() => {
                self.diags.err(span, "E0602", "a task cannot return a task")
            }
            _ => {}
        }
    }

    fn cond(&mut self, e: &mut Expr) {
        let t = self.expr(e, Some(&Ty::Bool));
        if !compatible(&t, &Ty::Bool) {
            self.diags.err(
                e.span,
                "E0204",
                format!("condition must be `bool`, found `{t}`"),
            );
        }
    }

    fn expr(&mut self, e: &mut Expr, expect: Option<&Ty>) -> Ty {
        let t = self.expr_inner(e, expect);
        e.ty = t.clone();
        t
    }

    fn int_lit_ty(&self, suffix: &Option<Ty>, expect: Option<&Ty>) -> Ty {
        match (suffix, expect) {
            (Some(t), _) => t.clone(),
            (None, Some(t @ (Ty::Int(_) | Ty::F32 | Ty::F64))) => t.clone(),
            _ => I64,
        }
    }

    fn expr_inner(&mut self, e: &mut Expr, expect: Option<&Ty>) -> Ty {
        let span = e.span;
        match &mut e.kind {
            ExprKind::Int(v, suffix) => {
                let t = self.int_lit_ty(suffix, expect);
                if let Ty::Int(it) = t
                    && (*v > i128::MAX as u128 || *v as i128 > it.max())
                {
                    self.diags.err(
                        span,
                        "E0210",
                        format!("literal `{v}` does not fit in `{t}`"),
                    );
                }
                t
            }
            ExprKind::Float(_, suffix) => match (suffix, expect) {
                (Some(t), _) => t.clone(),
                (None, Some(t @ (Ty::F32 | Ty::F64))) => t.clone(),
                _ => Ty::F64,
            },
            ExprKind::Bool(_) => Ty::Bool,
            ExprKind::Str(_) => Ty::Str,
            ExprKind::Var(name, id) => match self.lookup(name) {
                Some(v) => {
                    *id = v.id;
                    v.ty.clone()
                }
                None => {
                    self.diags
                        .err(span, "E0201", format!("unknown variable `{name}`"));
                    Ty::Err
                }
            },
            ExprKind::Unary(UnOp::Neg, inner) if matches!(inner.kind, ExprKind::Int(..)) => {
                let ExprKind::Int(v, suffix) = &inner.kind else {
                    unreachable!()
                };
                let (v, suffix) = (*v, suffix.clone());
                let t = self.int_lit_ty(&suffix, expect);
                inner.ty = t.clone();
                match &t {
                    Ty::Int(it) if !it.signed => {
                        self.diags.err(
                            span,
                            "E0206",
                            format!("unary `-` is not defined for `{t}`"),
                        );
                    }
                    Ty::Int(it) if v > i128::MAX as u128 || v as i128 > -it.min() => {
                        self.diags.err(
                            span,
                            "E0210",
                            format!("literal `-{v}` does not fit in `{t}`"),
                        );
                    }
                    _ => {}
                }
                t
            }
            ExprKind::Unary(op, inner) => {
                let t = self.expr(inner, expect);
                let ok = match op {
                    UnOp::Neg => {
                        matches!(t, Ty::Int(IntTy { signed: true, .. }) | Ty::F32 | Ty::F64)
                    }
                    UnOp::Not => t == Ty::Bool,
                };
                if !ok && !t.is_err() {
                    let sym = if *op == UnOp::Neg { "-" } else { "!" };
                    self.diags.err(
                        span,
                        "E0206",
                        format!("unary `{sym}` is not defined for `{t}`"),
                    );
                    return Ty::Err;
                }
                t
            }
            ExprKind::Binary(op, l, r) => {
                let op = *op;
                if matches!(op, BinOp::LAnd | BinOp::LOr) {
                    for side in [l, r] {
                        let t = self.expr(side, Some(&Ty::Bool));
                        if !compatible(&t, &Ty::Bool) {
                            self.diags.err(
                                side.span,
                                "E0204",
                                format!("`{}` needs `bool`, found `{t}`", op.sym()),
                            );
                        }
                    }
                    return Ty::Bool;
                }
                let hint = if op.is_cmp() { None } else { expect };
                let (lt, rt) = if untyped_lit(l) && !untyped_lit(r) {
                    let rt = self.expr(r, hint);
                    (self.expr(l, Some(&rt)), rt)
                } else {
                    let lt = self.expr(l, hint);
                    (lt.clone(), self.expr(r, Some(&lt)))
                };
                if lt.is_err() || rt.is_err() {
                    return if op.is_cmp() { Ty::Bool } else { Ty::Err };
                }
                if lt != rt {
                    self.diags.err(
                        span,
                        "E0204",
                        format!("`{}` operands differ: `{lt}` and `{rt}`", op.sym()),
                    );
                    return Ty::Err;
                }
                if !lt.is_scalar() {
                    self.diags.err(
                        span,
                        "E0215",
                        format!("`{lt}` does not support `{}`", op.sym()),
                    );
                    return Ty::Err;
                }
                use BinOp::*;
                let ok = match op {
                    Add | Sub | Mul | Div | Rem | Lt | Le | Gt | Ge => {
                        matches!(lt, Ty::Int(_) | Ty::F32 | Ty::F64)
                    }
                    And | Or | Xor => matches!(lt, Ty::Int(_) | Ty::Bool),
                    Shl | Shr => matches!(lt, Ty::Int(_)),
                    Eq | Ne => true,
                    LAnd | LOr => unreachable!(),
                };
                if !ok {
                    self.diags.err(
                        span,
                        "E0206",
                        format!("`{}` is not defined for `{lt}`", op.sym()),
                    );
                    return Ty::Err;
                }
                if op.is_cmp() { Ty::Bool } else { lt }
            }
            ExprKind::Cast(inner, to) => {
                let from = self.expr(inner, None);
                let to = to.clone();
                let ok = matches!(
                    (&from, &to),
                    (Ty::Int(_), Ty::Int(_) | Ty::F32 | Ty::F64)
                        | (Ty::F32 | Ty::F64, Ty::Int(_) | Ty::F32 | Ty::F64)
                        | (Ty::Bool, Ty::Int(_) | Ty::Bool)
                        | (Ty::Err, _)
                );
                if !ok {
                    self.diags
                        .err(span, "E0209", format!("cannot cast `{from}` to `{to}`"));
                    return Ty::Err;
                }
                to
            }
            ExprKind::Call(callee, args) => {
                let callee = callee.clone();
                self.call(&callee, args, expect, span)
            }
            ExprKind::Spawn(call) => {
                let ExprKind::Call(callee, _) = &call.kind else {
                    unreachable!()
                };
                let ok = match callee {
                    Callee::Named(n) => self.sigs.get(n).is_some_and(|s| !s.ext),
                    Callee::Module(..) => true,
                };
                self.suspenders.push(Suspender::Spawn(span));
                let t = self.expr(call, None);
                if !ok {
                    self.diags.err(
                        span,
                        "E0225",
                        "`spawn` needs a Xir function (not a builtin or `ext fn`)",
                    );
                    return Ty::Err;
                }
                if t.is_err() {
                    return Ty::Err;
                }
                Ty::Task(Box::new(t))
            }
            ExprKind::Try(inner) => {
                let t = self.expr(inner, None);
                if !matches!(self.ret, Ty::Res(_)) {
                    self.diags.err(
                        span,
                        "E0223",
                        format!(
                            "`?` needs the function to return `res[..]`, it returns `{}`",
                            self.ret
                        ),
                    );
                }
                match t {
                    Ty::Res(v) => *v,
                    Ty::Err => Ty::Err,
                    t => {
                        self.diags
                            .err(span, "E0204", format!("`?` needs `res[..]`, found `{t}`"));
                        Ty::Err
                    }
                }
            }
            ExprKind::Index(base, idx) => {
                let bt = self.expr(base, None);
                if matches!(bt, Ty::Array(..)) && place_root(base).is_none() {
                    self.diags.err(
                        base.span,
                        "E0217",
                        "indexed array must be a variable or an element of one",
                    );
                }
                let it = self.expr(idx, None);
                if !matches!(it, Ty::Int(_) | Ty::Err) {
                    self.diags.err(
                        idx.span,
                        "E0204",
                        format!("index must be an integer, found `{it}`"),
                    );
                }
                match bt {
                    Ty::Array(elem, n) => {
                        if let ExprKind::Int(v, _) = idx.kind
                            && v >= n as u128
                        {
                            self.diags.err(
                                idx.span,
                                "E0221",
                                format!("index {v} is out of bounds for length {n}"),
                            );
                        }
                        *elem
                    }
                    Ty::Buf(elem) => *elem,
                    Ty::Str => U8,
                    Ty::Err => Ty::Err,
                    t => {
                        self.diags.err(span, "E0216", format!("cannot index `{t}`"));
                        Ty::Err
                    }
                }
            }
            ExprKind::ArrayLit(elems) => {
                let (elem_hint, n_hint) = match expect {
                    Some(Ty::Array(e, n)) => (Some((**e).clone()), Some(*n)),
                    _ => (None, None),
                };
                let mut et = elem_hint.clone();
                for el in elems.iter_mut() {
                    let t = self.expr(el, et.as_ref());
                    match &et {
                        None => et = Some(t),
                        Some(want) if !compatible(want, &t) => {
                            self.diags.err(
                                el.span,
                                "E0204",
                                format!("expected `{want}`, found `{t}`"),
                            );
                        }
                        _ => {}
                    }
                }
                if let Some(n) = n_hint
                    && n != elems.len() as u64
                {
                    self.diags.err(
                        span,
                        "E0218",
                        format!("array literal has {} elements, type needs {n}", elems.len()),
                    );
                    return Ty::Err;
                }
                let et = et.unwrap_or(Ty::Err);
                if !et.is_plain() && !et.is_err() {
                    self.diags.err(
                        span,
                        "E0215",
                        format!("array elements must be scalars or arrays, found `{et}`"),
                    );
                    return Ty::Err;
                }
                Ty::Array(Box::new(et), elems.len() as u64)
            }
            ExprKind::ArrayRepeat(v, n) => {
                let n = *n;
                let hint = match expect {
                    Some(Ty::Array(e, _)) => Some((**e).clone()),
                    _ => None,
                };
                let et = self.expr(v, hint.as_ref());
                if let Some(Ty::Array(_, want)) = expect
                    && *want != n
                {
                    self.diags.err(
                        span,
                        "E0218",
                        format!("array has {n} elements, type needs {want}"),
                    );
                    return Ty::Err;
                }
                if !et.is_plain() && !et.is_err() {
                    self.diags.err(
                        span,
                        "E0215",
                        format!("array elements must be scalars or arrays, found `{et}`"),
                    );
                    return Ty::Err;
                }
                Ty::Array(Box::new(et), n)
            }
        }
    }

    fn args_against(&mut self, name: &str, params: &[Ty], args: &mut [Expr], span: Span) {
        if params.len() != args.len() {
            let msg = format!(
                "`{name}` takes {} argument(s), got {}",
                params.len(),
                args.len()
            );
            self.diags.err(span, "E0205", msg);
        }
        for (i, a) in args.iter_mut().enumerate() {
            let pt = params.get(i);
            let at = self.expr(a, pt);
            if let Some(pt) = pt {
                self.mismatch(a.span, pt, &at);
            }
        }
    }

    fn call(&mut self, callee: &Callee, args: &mut [Expr], expect: Option<&Ty>, span: Span) -> Ty {
        match callee {
            Callee::Module(m, f) => {
                if !self.uses.iter().any(|(u, _)| u == m) {
                    self.diags.err(
                        span,
                        "E0903",
                        format!("module `{m}` is not imported; add `use {m}`"),
                    );
                    return Ty::Err;
                }
                let Some(sig) = self.ifaces.get(m).and_then(|i| i.funcs.get(f)).cloned() else {
                    if self.ifaces.contains_key(m) {
                        self.diags.err(
                            span,
                            "E0202",
                            format!("module `{m}` has no function `{f}`"),
                        );
                    }
                    return Ty::Err;
                };
                self.suspenders
                    .push(Suspender::Module(span, m.clone(), f.clone()));
                self.args_against(&format!("{m}.{f}"), &sig.params, args, span);
                sig.ret
            }
            Callee::Named(name) => {
                if let Some(sig) = self.sigs.get(name).cloned() {
                    self.suspenders.push(Suspender::Call(span, name.clone()));
                    self.args_against(name, &sig.params, args, span);
                    return sig.ret;
                }
                if BUILTINS.contains(&name.as_str()) {
                    if builtin_suspends(name) {
                        self.suspenders.push(Suspender::Builtin(span));
                    }
                    return self.builtin(name, args, expect, span);
                }
                self.diags
                    .err(span, "E0202", format!("unknown function `{name}`"));
                for a in args.iter_mut() {
                    self.expr(a, None);
                }
                Ty::Err
            }
        }
    }

    fn arity(&mut self, name: &str, args: &[Expr], n: usize, span: Span) -> bool {
        if args.len() != n {
            self.diags.err(
                span,
                "E0205",
                format!("`{name}` takes {n} argument(s), got {}", args.len()),
            );
            return false;
        }
        true
    }

    fn want(&mut self, a: &Expr, t: &Ty, ok: bool, what: &str) {
        if !ok && !t.is_err() {
            self.diags
                .err(a.span, "E0204", format!("expected {what}, found `{t}`"));
        }
    }

    fn builtin(&mut self, name: &str, args: &mut [Expr], expect: Option<&Ty>, span: Span) -> Ty {
        let n = match name {
            "print" | "println" => args.len(),
            "yield_now" | "now_ns" => 0,
            "len" | "sleep_ms" | "read_file" | "wait" | "is_err" | "val" | "err" | "ok"
            | "fail" | "sort" | "sum" => 1,
            _ => 2,
        };
        if !self.arity(name, args, n, span) {
            for a in args.iter_mut() {
                self.expr(a, None);
            }
            return Ty::Err;
        }
        let bytes = "`str` or `buf[u8]`";
        match name {
            "print" | "println" => {
                for a in args.iter_mut() {
                    let t = self.expr(a, None);
                    self.want(
                        a,
                        &t,
                        t.is_scalar() || t.is_bytes(),
                        "a scalar, `str` or `buf[u8]`",
                    );
                }
                Ty::Unit
            }
            "len" => {
                let t = self.expr(&mut args[0], None);
                self.want(
                    &args[0],
                    &t,
                    matches!(t, Ty::Buf(_) | Ty::Str | Ty::Array(..)),
                    "an array, `buf` or `str`",
                );
                I64
            }
            "buf" => {
                let nt = self.expr(&mut args[0], Some(&I64));
                self.want(&args[0], &nt, matches!(nt, Ty::Int(_)), "an integer length");
                let hint = match expect {
                    Some(Ty::Buf(e)) => Some((**e).clone()),
                    _ => None,
                };
                let vt = self.expr(&mut args[1], hint.as_ref());
                self.want(&args[1], &vt, vt.is_scalar(), "a scalar fill value");
                if vt.is_err() {
                    Ty::Err
                } else {
                    Ty::Buf(Box::new(vt))
                }
            }
            "copy" => {
                let dt = self.expr(&mut args[0], None);
                self.want(&args[0], &dt, matches!(dt, Ty::Buf(_)), "a `buf`");
                let st = self.expr(&mut args[1], Some(&dt));
                self.mismatch(args[1].span, &dt, &st);
                Ty::Unit
            }
            "sleep_ms" => {
                let t = self.expr(&mut args[0], Some(&I64));
                self.mismatch(args[0].span, &I64, &t);
                Ty::Unit
            }
            "yield_now" => Ty::Unit,
            "now_ns" => I64,
            "read_file" => {
                let t = self.expr(&mut args[0], None);
                self.want(&args[0], &t, t.is_bytes(), bytes);
                Ty::Res(Box::new(Ty::Buf(Box::new(U8))))
            }
            "write_file" => {
                for a in args.iter_mut() {
                    let t = self.expr(a, None);
                    self.want(a, &t, t.is_bytes(), bytes);
                }
                Ty::Res(Box::new(I64))
            }
            "wait" => match self.expr(&mut args[0], None) {
                Ty::Task(t) => *t,
                Ty::Err => Ty::Err,
                t => {
                    self.want(&args[0], &t, false, "a `task`");
                    Ty::Err
                }
            },
            "is_err" | "val" | "err" => match self.expr(&mut args[0], None) {
                Ty::Res(t) => match name {
                    "is_err" => Ty::Bool,
                    "err" => I32,
                    _ => *t,
                },
                Ty::Err => Ty::Err,
                t => {
                    self.want(&args[0], &t, false, "a `res`");
                    Ty::Err
                }
            },
            "ok" => {
                let hint = match expect {
                    Some(Ty::Res(e)) => Some((**e).clone()),
                    _ => None,
                };
                let t = self.expr(&mut args[0], hint.as_ref());
                if t.is_err() {
                    return Ty::Err;
                }
                let r = Ty::Res(Box::new(t));
                self.valid_ty(&r, span);
                r
            }
            "fail" => {
                let t = self.expr(&mut args[0], Some(&I32));
                self.mismatch(args[0].span, &I32, &t);
                match expect {
                    Some(r @ Ty::Res(_)) => r.clone(),
                    _ => {
                        self.diags.err(span, "E0224", "cannot infer the `res` type of `fail`; use it where `res[T]` is expected");
                        Ty::Err
                    }
                }
            }
            "sort" | "sum" => {
                let want = Ty::Buf(Box::new(I64));
                let t = self.expr(&mut args[0], Some(&want));
                self.mismatch(args[0].span, &want, &t);
                if name == "sort" { Ty::Unit } else { I64 }
            }
            "count" => {
                let t = self.expr(&mut args[0], None);
                self.want(&args[0], &t, t.is_bytes(), bytes);
                let v = self.expr(&mut args[1], Some(&U8));
                self.mismatch(args[1].span, &U8, &v);
                I64
            }
            "find" | "edit_distance" => {
                for a in args.iter_mut() {
                    let t = self.expr(a, None);
                    self.want(a, &t, t.is_bytes(), bytes);
                }
                I64
            }
            _ => unreachable!("builtin {name}"),
        }
    }
}

/// The variable at the root of a place expression (`a`, `a[i]`, `a[i][j]`).
pub fn place_root(e: &Expr) -> Option<&str> {
    match &e.kind {
        ExprKind::Var(n, _) => Some(n),
        ExprKind::Index(b, _) => place_root(b),
        _ => None,
    }
}
