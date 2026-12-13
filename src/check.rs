//! Xir's own checks, run before any LLVM work: names, types, mutability,
//! control flow (missing return, break outside loop), literal ranges.

use crate::ast::*;
use crate::diag::Diags;
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub struct FnSig {
    pub params: Vec<Ty>,
    pub ret: Ty,
}

pub type Sigs = HashMap<String, FnSig>;

struct Var {
    id: VarId,
    ty: Ty,
    mutable: bool,
}

struct Checker<'a> {
    sigs: &'a Sigs,
    diags: &'a mut Diags,
    scopes: Vec<HashMap<String, Var>>,
    next_id: VarId,
    loop_depth: u32,
    ret: Ty,
}

pub fn check(m: &mut Module, diags: &mut Diags) -> Sigs {
    let mut sigs = Sigs::new();
    for f in &m.funcs {
        if f.name.starts_with("xir_") {
            diags.err(f.span, "E0207", format!("name `{}` is reserved (prefix `xir_`)", f.name));
        }
        if sigs.contains_key(&f.name) {
            diags.err(f.span, "E0203", format!("duplicate function `{}`", f.name));
            continue;
        }
        for p in &f.params {
            if matches!(p.ty, Ty::Array(..)) {
                diags.err(p.span, "E0215", format!("array parameter `{}` is not allowed", p.name));
            }
        }
        if matches!(f.ret, Ty::Array(..)) {
            diags.err(f.span, "E0215", format!("function `{}` cannot return an array", f.name));
        }
        sigs.insert(
            f.name.clone(),
            FnSig { params: f.params.iter().map(|p| p.ty.clone()).collect(), ret: f.ret.clone() },
        );
    }
    if let Some(f) = m.funcs.iter().find(|f| f.name == "main") {
        let ok_ret = matches!(f.ret, Ty::Unit) || f.ret == Ty::Int(IntTy { signed: true, bits: 32 });
        if !f.params.is_empty() || !ok_ret || f.body.is_none() {
            diags.err(f.span, "E0219", "main must be `fn main()` or `fn main() -> i32`");
        }
    }
    for f in &mut m.funcs {
        let Some(body) = f.body.as_mut() else { continue };
        let mut c = Checker { sigs: &sigs, diags, scopes: vec![HashMap::new()], next_id: 0, loop_depth: 0, ret: f.ret.clone() };
        for p in &mut f.params {
            if c.scopes[0].contains_key(&p.name) {
                c.diags.err(p.span, "E0203", format!("duplicate parameter `{}`", p.name));
            }
            p.id = c.fresh();
            c.scopes[0].insert(p.name.clone(), Var { id: p.id, ty: p.ty.clone(), mutable: false });
        }
        c.block(body, false);
        if f.ret != Ty::Unit && !terminates(body) {
            diags.err(f.span, "E0212", format!("function `{}` can reach its end without `ret`", f.name));
        }
    }
    sigs
}

fn compatible(a: &Ty, b: &Ty) -> bool {
    a.is_err() || b.is_err() || a == b
}

/// Literal whose type is decided by context (no suffix).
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
        StmtKind::If { then, els: Some(e), .. } => terminates(then) && terminates(e),
        StmtKind::While { cond, body } => matches!(cond.kind, ExprKind::Bool(true)) && !has_break(body),
        _ => false,
    }
}

/// Does this loop body contain a `break` that targets this loop?
fn has_break(b: &Block) -> bool {
    b.stmts.iter().any(|s| match &s.kind {
        StmtKind::Break => true,
        StmtKind::Block(b) => has_break(b),
        StmtKind::If { then, els, .. } => has_break(then) || els.as_ref().is_some_and(has_break),
        _ => false, // nested while: its breaks are its own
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

    fn stmt(&mut self, s: &mut Stmt) {
        match &mut s.kind {
            StmtKind::Let { name, id, mutable, ty, init } => {
                let t = self.expr(init, ty.as_ref());
                let decl = match ty {
                    Some(declared) => {
                        if !compatible(declared, &t) {
                            self.diags.err(init.span, "E0204", format!("expected `{declared}`, found `{t}`"));
                        }
                        declared.clone()
                    }
                    None => t,
                };
                if decl == Ty::Unit {
                    self.diags.err(init.span, "E0204", "cannot bind a unit value");
                }
                *id = self.fresh();
                let v = Var { id: *id, ty: decl, mutable: *mutable };
                self.scopes.last_mut().unwrap().insert(name.clone(), v);
            }
            StmtKind::Assign { target, value } => {
                let tt = self.expr(target, None);
                let root = place_root(target);
                match root.and_then(|n| self.lookup(n)) {
                    Some(v) if !v.mutable => {
                        let msg = format!("cannot assign to immutable `{}`", root.unwrap());
                        self.diags.err(target.span, "E0208", msg);
                    }
                    _ => {}
                }
                let vt = self.expr(value, Some(&tt));
                if !compatible(&tt, &vt) {
                    self.diags.err(value.span, "E0204", format!("expected `{tt}`, found `{vt}`"));
                }
            }
            StmtKind::If { cond, then, els } => {
                self.cond(cond);
                self.block(then, true);
                if let Some(e) = els {
                    self.block(e, true);
                }
            }
            StmtKind::While { cond, body } => {
                self.cond(cond);
                self.loop_depth += 1;
                self.block(body, true);
                self.loop_depth -= 1;
            }
            StmtKind::Break | StmtKind::Continue => {
                if self.loop_depth == 0 {
                    self.diags.err(s.span, "E0211", "`break`/`continue` outside of `while`");
                }
            }
            StmtKind::Ret(v) => {
                let ret = self.ret.clone();
                match (v, &ret) {
                    (None, Ty::Unit) => {}
                    (None, t) => self.diags.err(s.span, "E0213", format!("`ret` needs a value of type `{t}`")),
                    (Some(e), Ty::Unit) => {
                        self.expr(e, None);
                        self.diags.err(e.span, "E0213", "unit function cannot return a value");
                    }
                    (Some(e), t) => {
                        let et = self.expr(e, Some(t));
                        if !compatible(t, &et) {
                            self.diags.err(e.span, "E0204", format!("expected `{t}`, found `{et}`"));
                        }
                    }
                }
            }
            StmtKind::Expr(e) => {
                self.expr(e, None);
                if !matches!(e.kind, ExprKind::Call(..)) {
                    self.diags.err(e.span, "E0214", "expression result is unused");
                }
            }
            StmtKind::Block(b) => self.block(b, true),
        }
    }

    fn cond(&mut self, e: &mut Expr) {
        let t = self.expr(e, Some(&Ty::Bool));
        if !compatible(&t, &Ty::Bool) {
            self.diags.err(e.span, "E0204", format!("condition must be `bool`, found `{t}`"));
        }
    }

    fn expr(&mut self, e: &mut Expr, expect: Option<&Ty>) -> Ty {
        let t = self.expr_inner(e, expect);
        e.ty = t.clone();
        t
    }

    fn int_lit_ty(&mut self, suffix: &Option<Ty>, expect: Option<&Ty>) -> Ty {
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
                    && (*v as i128 > it.max() || *v > i128::MAX as u128) {
                        self.diags.err(span, "E0210", format!("literal `{v}` does not fit in `{t}`"));
                    }
                t
            }
            ExprKind::Float(_, suffix) => match (suffix, expect) {
                (Some(t), _) => t.clone(),
                (None, Some(t @ (Ty::F32 | Ty::F64))) => t.clone(),
                _ => Ty::F64,
            },
            ExprKind::Bool(_) => Ty::Bool,
            ExprKind::Var(name, id) => match self.lookup(name) {
                Some(v) => {
                    *id = v.id;
                    v.ty.clone()
                }
                None => {
                    self.diags.err(span, "E0201", format!("unknown variable `{name}`"));
                    Ty::Err
                }
            },
            ExprKind::Unary(UnOp::Neg, inner) if matches!(inner.kind, ExprKind::Int(..)) => {
                let ExprKind::Int(v, suffix) = &inner.kind else { unreachable!() };
                let (v, suffix) = (*v, suffix.clone());
                let t = self.int_lit_ty(&suffix, expect);
                inner.ty = t.clone();
                match &t {
                    Ty::Int(it) if !it.signed => {
                        self.diags.err(span, "E0206", format!("unary `-` is not defined for `{t}`"));
                    }
                    Ty::Int(it) if v as i128 > -it.min() || v > i128::MAX as u128 => {
                        self.diags.err(span, "E0210", format!("literal `-{v}` does not fit in `{t}`"));
                    }
                    _ => {}
                }
                t
            }
            ExprKind::Unary(op, inner) => {
                let t = self.expr(inner, expect);
                let ok = match op {
                    UnOp::Neg => matches!(t, Ty::Int(IntTy { signed: true, .. }) | Ty::F32 | Ty::F64),
                    UnOp::Not => t == Ty::Bool,
                };
                if !ok && !t.is_err() {
                    let sym = if *op == UnOp::Neg { "-" } else { "!" };
                    self.diags.err(span, "E0206", format!("unary `{sym}` is not defined for `{t}`"));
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
                            self.diags.err(side.span, "E0204", format!("`{}` needs `bool`, found `{t}`", op.sym()));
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
                    let msg = format!("`{}` operands differ: `{lt}` and `{rt}`", op.sym());
                    self.diags.err(span, "E0204", msg);
                    return Ty::Err;
                }
                if matches!(lt, Ty::Array(..)) {
                    self.diags.err(span, "E0215", format!("arrays do not support `{}`", op.sym()));
                    return Ty::Err;
                }
                use BinOp::*;
                let ok = match op {
                    Add | Sub | Mul | Div | Rem | Lt | Le | Gt | Ge => matches!(lt, Ty::Int(_) | Ty::F32 | Ty::F64),
                    And | Or | Xor => matches!(lt, Ty::Int(_) | Ty::Bool),
                    Shl | Shr => matches!(lt, Ty::Int(_)),
                    Eq | Ne => matches!(lt, Ty::Int(_) | Ty::F32 | Ty::F64 | Ty::Bool),
                    LAnd | LOr => unreachable!(),
                };
                if !ok {
                    self.diags.err(span, "E0206", format!("`{}` is not defined for `{lt}`", op.sym()));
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
                    self.diags.err(span, "E0209", format!("cannot cast `{from}` to `{to}`"));
                    return Ty::Err;
                }
                to
            }
            ExprKind::Call(name, args) => {
                let Some(sig) = self.sigs.get(name.as_str()) else {
                    self.diags.err(span, "E0202", format!("unknown function `{name}`"));
                    for a in args.iter_mut() {
                        self.expr(a, None);
                    }
                    return Ty::Err;
                };
                let sig = sig.clone();
                if sig.params.len() != args.len() {
                    let msg = format!("`{name}` takes {} argument(s), got {}", sig.params.len(), args.len());
                    self.diags.err(span, "E0205", msg);
                }
                for (i, a) in args.iter_mut().enumerate() {
                    let pt = sig.params.get(i);
                    let at = self.expr(a, pt);
                    if let Some(pt) = pt
                        && !compatible(pt, &at) {
                            self.diags.err(a.span, "E0204", format!("expected `{pt}`, found `{at}`"));
                        }
                }
                sig.ret
            }
            ExprKind::Index(base, idx) => {
                let bt = self.expr(base, None);
                if place_root(base).is_none() {
                    self.diags.err(base.span, "E0217", "indexed value must be a variable or an element of one");
                }
                let it = self.expr(idx, None);
                if !matches!(it, Ty::Int(_) | Ty::Err) {
                    self.diags.err(idx.span, "E0204", format!("index must be an integer, found `{it}`"));
                }
                match bt {
                    Ty::Array(elem, n) => {
                        if let ExprKind::Int(v, _) = idx.kind
                            && v >= n as u128 {
                                self.diags.err(idx.span, "E0221", format!("index {v} is out of bounds for length {n}"));
                            }
                        *elem
                    }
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
                            self.diags.err(el.span, "E0204", format!("expected `{want}`, found `{t}`"));
                        }
                        _ => {}
                    }
                }
                if let Some(n) = n_hint
                    && n != elems.len() as u64 {
                        let msg = format!("array literal has {} elements, type needs {n}", elems.len());
                        self.diags.err(span, "E0218", msg);
                        return Ty::Err;
                    }
                let et = et.unwrap_or(Ty::Err);
                if matches!(et, Ty::Unit) {
                    self.diags.err(span, "E0204", "array elements cannot be unit");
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
                    && *want != n {
                        self.diags.err(span, "E0218", format!("array has {n} elements, type needs {want}"));
                        return Ty::Err;
                    }
                Ty::Array(Box::new(et), n)
            }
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
