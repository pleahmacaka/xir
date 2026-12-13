use crate::ast::*;
use crate::diag::{Diags, Span};
use crate::lex::Tok;

pub struct Parser<'a> {
    toks: Vec<(Tok, Span)>,
    pos: usize,
    diags: &'a mut Diags,
    next_site: SiteId,
    next_loop: LoopId,
}

/// Parse errors abort the current item; the parser resyncs at the next item.
struct Bail;
type PResult<T> = Result<T, Bail>;

pub fn parse(toks: Vec<(Tok, Span)>, diags: &mut Diags) -> Module {
    let mut p = Parser {
        toks,
        pos: 0,
        diags,
        next_site: 0,
        next_loop: 0,
    };
    let mut m = Module::default();
    loop {
        while p.eat(&Tok::Semi) {}
        match p.peek() {
            Tok::Eof => break,
            Tok::Use => {
                let span = p.bump().1;
                match p.ident() {
                    Ok((name, _)) => m.uses.push((name, span)),
                    Err(Bail) => p.resync(),
                }
            }
            Tok::Fn | Tok::Ext | Tok::Sync => match p.item() {
                Ok(f) => m.funcs.push(f),
                Err(Bail) => p.resync(),
            },
            t => {
                let msg = format!(
                    "expected `fn`, `sync fn`, `ext fn` or `use`, found {}",
                    t.describe()
                );
                p.diags.err(p.span(), "E0105", msg);
                p.resync();
            }
        }
    }
    m
}

impl Parser<'_> {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos].0
    }
    fn span(&self) -> Span {
        self.toks[self.pos].1
    }
    fn bump(&mut self) -> (Tok, Span) {
        let t = self.toks[self.pos].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }
    fn eat(&mut self, t: &Tok) -> bool {
        if self.peek() == t {
            self.bump();
            true
        } else {
            false
        }
    }
    fn expect(&mut self, t: Tok) -> PResult<Span> {
        if self.peek() == &t {
            Ok(self.bump().1)
        } else {
            let msg = format!(
                "expected {}, found {}",
                t.describe(),
                self.peek().describe()
            );
            self.diags.err(self.span(), "E0101", msg);
            Err(Bail)
        }
    }
    fn resync(&mut self) {
        self.bump();
        while !matches!(
            self.peek(),
            Tok::Fn | Tok::Ext | Tok::Sync | Tok::Use | Tok::Eof
        ) {
            self.bump();
        }
    }
    fn ident(&mut self) -> PResult<(String, Span)> {
        match self.peek().clone() {
            Tok::Ident(s) => Ok((s, self.bump().1)),
            t => {
                let msg = format!("expected identifier, found {}", t.describe());
                self.diags.err(self.span(), "E0101", msg);
                Err(Bail)
            }
        }
    }
    fn mk(&mut self, kind: ExprKind, span: Span) -> Expr {
        self.next_site += 1;
        Expr {
            kind,
            span,
            site: self.next_site,
            ty: Ty::Err,
        }
    }

    fn item(&mut self) -> PResult<Func> {
        let span = self.span();
        let is_ext = self.eat(&Tok::Ext);
        let sync_decl = !is_ext && self.eat(&Tok::Sync);
        self.expect(Tok::Fn)?;
        let (name, _) = self.ident()?;
        self.expect(Tok::LParen)?;
        let mut params = Vec::new();
        while self.peek() != &Tok::RParen {
            let (pname, pspan) = self.ident()?;
            self.expect(Tok::Colon)?;
            let ty = self.ty()?;
            params.push(Param {
                name: pname,
                id: 0,
                ty,
                span: pspan,
            });
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        self.expect(Tok::RParen)?;
        let ret = if self.eat(&Tok::Arrow) {
            self.ty()?
        } else {
            Ty::Unit
        };
        let body = if is_ext { None } else { Some(self.block()?) };
        Ok(Func {
            name,
            params,
            ret,
            body,
            sync_decl,
            span,
        })
    }

    fn ty(&mut self) -> PResult<Ty> {
        match self.peek().clone() {
            Tok::Ident(s) if matches!(s.as_str(), "buf" | "res" | "task") => {
                self.bump();
                self.expect(Tok::LBracket)?;
                let inner = Box::new(self.ty()?);
                self.expect(Tok::RBracket)?;
                Ok(match s.as_str() {
                    "buf" => Ty::Buf(inner),
                    "res" => Ty::Res(inner),
                    _ => Ty::Task(inner),
                })
            }
            Tok::Ident(s) => match Ty::from_name(&s) {
                Some(t) => {
                    self.bump();
                    Ok(t)
                }
                None => {
                    self.diags
                        .err(self.span(), "E0103", format!("unknown type `{s}`"));
                    Err(Bail)
                }
            },
            Tok::LBracket => {
                self.bump();
                let elem = self.ty()?;
                self.expect(Tok::Semi)?;
                let n = self.array_len()?;
                self.expect(Tok::RBracket)?;
                Ok(Ty::Array(Box::new(elem), n))
            }
            t => {
                let msg = format!("expected type, found {}", t.describe());
                self.diags.err(self.span(), "E0103", msg);
                Err(Bail)
            }
        }
    }

    fn array_len(&mut self) -> PResult<u64> {
        match self.peek().clone() {
            Tok::Int(v, None) if v > 0 && v <= u32::MAX as u128 => {
                self.bump();
                Ok(v as u64)
            }
            t => {
                let msg = format!(
                    "expected array length (1..=4294967295, no suffix), found {}",
                    t.describe()
                );
                self.diags.err(self.span(), "E0101", msg);
                Err(Bail)
            }
        }
    }

    fn block(&mut self) -> PResult<Block> {
        self.expect(Tok::LBrace)?;
        let mut stmts = Vec::new();
        loop {
            while self.eat(&Tok::Semi) {}
            if self.eat(&Tok::RBrace) {
                break;
            }
            if self.peek() == &Tok::Eof {
                self.expect(Tok::RBrace)?;
            }
            stmts.push(self.stmt()?);
            if !matches!(self.peek(), Tok::Semi | Tok::RBrace) {
                let msg = format!(
                    "expected end of statement, found {}",
                    self.peek().describe()
                );
                self.diags.err(self.span(), "E0101", msg);
                return Err(Bail);
            }
        }
        Ok(Block { stmts })
    }

    fn stmt(&mut self) -> PResult<Stmt> {
        let span = self.span();
        let kind = match self.peek() {
            Tok::Let => {
                self.bump();
                let mutable = self.eat(&Tok::Mut);
                let (name, _) = self.ident()?;
                let ty = if self.eat(&Tok::Colon) {
                    Some(self.ty()?)
                } else {
                    None
                };
                self.expect(Tok::Assign)?;
                let init = self.expr()?;
                StmtKind::Let {
                    name,
                    id: 0,
                    mutable,
                    ty,
                    init,
                }
            }
            Tok::Ret => {
                self.bump();
                if matches!(self.peek(), Tok::Semi | Tok::RBrace) {
                    StmtKind::Ret(None)
                } else {
                    StmtKind::Ret(Some(self.expr()?))
                }
            }
            Tok::If => return self.if_stmt(),
            Tok::While => {
                self.bump();
                let cond = self.expr()?;
                self.next_loop += 1;
                let id = self.next_loop;
                let body = self.block()?;
                StmtKind::While { id, cond, body }
            }
            Tok::Break => {
                self.bump();
                StmtKind::Break
            }
            Tok::Continue => {
                self.bump();
                StmtKind::Continue
            }
            Tok::LBrace => StmtKind::Block(self.block()?),
            _ => {
                let e = self.expr()?;
                let op = match self.peek() {
                    Tok::Assign => None,
                    Tok::PlusEq => Some(BinOp::Add),
                    Tok::MinusEq => Some(BinOp::Sub),
                    Tok::StarEq => Some(BinOp::Mul),
                    Tok::SlashEq => Some(BinOp::Div),
                    Tok::PercentEq => Some(BinOp::Rem),
                    _ => {
                        return Ok(Stmt {
                            kind: StmtKind::Expr(e),
                            span,
                        });
                    }
                };
                let op_span = self.bump().1;
                if !matches!(e.kind, ExprKind::Var(..) | ExprKind::Index(..)) {
                    self.diags.err(e.span, "E0104", "invalid assignment target");
                    return Err(Bail);
                }
                let rhs = self.expr()?;
                let value = match op {
                    None => rhs,
                    Some(op) => {
                        let lhs = e.clone();
                        self.mk(ExprKind::Binary(op, Box::new(lhs), Box::new(rhs)), op_span)
                    }
                };
                StmtKind::Assign { target: e, value }
            }
        };
        Ok(Stmt { kind, span })
    }

    fn if_stmt(&mut self) -> PResult<Stmt> {
        let span = self.expect(Tok::If)?;
        let cond = self.expr()?;
        let then = self.block()?;
        let els = if self.eat(&Tok::Else) {
            if self.peek() == &Tok::If {
                Some(Block {
                    stmts: vec![self.if_stmt()?],
                })
            } else {
                Some(self.block()?)
            }
        } else {
            None
        };
        Ok(Stmt {
            kind: StmtKind::If { cond, then, els },
            span,
        })
    }

    fn expr(&mut self) -> PResult<Expr> {
        self.binary(0)
    }

    fn binop(t: &Tok) -> Option<(BinOp, u8)> {
        use BinOp::*;
        Some(match t {
            Tok::OrOr => (LOr, 1),
            Tok::AndAnd => (LAnd, 2),
            Tok::EqEq => (Eq, 3),
            Tok::Ne => (Ne, 3),
            Tok::Lt => (Lt, 3),
            Tok::Le => (Le, 3),
            Tok::Gt => (Gt, 3),
            Tok::Ge => (Ge, 3),
            Tok::Pipe => (Or, 4),
            Tok::Caret => (Xor, 5),
            Tok::Amp => (And, 6),
            Tok::Shl => (Shl, 7),
            Tok::Shr => (Shr, 7),
            Tok::Plus => (Add, 8),
            Tok::Minus => (Sub, 8),
            Tok::Star => (Mul, 9),
            Tok::Slash => (Div, 9),
            Tok::Percent => (Rem, 9),
            _ => return None,
        })
    }

    fn binary(&mut self, min_prec: u8) -> PResult<Expr> {
        let mut lhs = self.cast()?;
        while let Some((op, prec)) = Self::binop(self.peek()) {
            if prec <= min_prec {
                break;
            }
            let span = self.bump().1;
            let rhs = self.binary(prec)?;
            if op.is_cmp()
                && let Some((op2, 3)) = Self::binop(self.peek())
            {
                let msg = format!("comparison `{}` cannot be chained; use `&&`", op2.sym());
                self.diags.err(self.span(), "E0101", msg);
                return Err(Bail);
            }
            lhs = self.mk(ExprKind::Binary(op, Box::new(lhs), Box::new(rhs)), span);
        }
        Ok(lhs)
    }

    fn cast(&mut self) -> PResult<Expr> {
        let mut e = self.unary()?;
        while self.peek() == &Tok::As {
            let span = self.bump().1;
            let ty = self.ty()?;
            e = self.mk(ExprKind::Cast(Box::new(e), ty), span);
        }
        Ok(e)
    }

    fn unary(&mut self) -> PResult<Expr> {
        let span = self.span();
        let op = match self.peek() {
            Tok::Minus => UnOp::Neg,
            Tok::Bang => UnOp::Not,
            Tok::Spawn => {
                self.bump();
                let call = self.postfix()?;
                if !matches!(call.kind, ExprKind::Call(..)) {
                    self.diags
                        .err(call.span, "E0102", "`spawn` needs a function call");
                    return Err(Bail);
                }
                return Ok(self.mk(ExprKind::Spawn(Box::new(call)), span));
            }
            _ => return self.postfix(),
        };
        self.bump();
        let inner = self.unary()?;
        Ok(self.mk(ExprKind::Unary(op, Box::new(inner)), span))
    }

    fn postfix(&mut self) -> PResult<Expr> {
        let mut e = self.primary()?;
        loop {
            match self.peek() {
                Tok::LBracket => {
                    let span = self.bump().1;
                    let idx = self.expr()?;
                    self.expect(Tok::RBracket)?;
                    e = self.mk(ExprKind::Index(Box::new(e), Box::new(idx)), span);
                }
                Tok::Question => {
                    let span = self.bump().1;
                    e = self.mk(ExprKind::Try(Box::new(e)), span);
                }
                _ => return Ok(e),
            }
        }
    }

    fn args(&mut self) -> PResult<Vec<Expr>> {
        self.expect(Tok::LParen)?;
        let mut args = Vec::new();
        while self.peek() != &Tok::RParen {
            args.push(self.expr()?);
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        self.expect(Tok::RParen)?;
        Ok(args)
    }

    fn primary(&mut self) -> PResult<Expr> {
        let span = self.span();
        let kind = match self.peek().clone() {
            Tok::Int(v, t) => {
                self.bump();
                ExprKind::Int(v, t)
            }
            Tok::Float(v, t) => {
                self.bump();
                ExprKind::Float(v, t)
            }
            Tok::Str(s) => {
                self.bump();
                ExprKind::Str(s)
            }
            Tok::True => {
                self.bump();
                ExprKind::Bool(true)
            }
            Tok::False => {
                self.bump();
                ExprKind::Bool(false)
            }
            Tok::Ident(name) => {
                self.bump();
                match self.peek() {
                    Tok::LParen => ExprKind::Call(Callee::Named(name), self.args()?),
                    Tok::Dot => {
                        self.bump();
                        let (f, _) = self.ident()?;
                        ExprKind::Call(Callee::Module(name, f), self.args()?)
                    }
                    _ => ExprKind::Var(name, 0),
                }
            }
            Tok::LParen => {
                self.bump();
                let e = self.expr()?;
                self.expect(Tok::RParen)?;
                return Ok(e);
            }
            Tok::LBracket => {
                self.bump();
                let first = self.expr()?;
                if self.eat(&Tok::Semi) {
                    let n = self.array_len()?;
                    self.expect(Tok::RBracket)?;
                    ExprKind::ArrayRepeat(Box::new(first), n)
                } else {
                    let mut elems = vec![first];
                    while self.eat(&Tok::Comma) {
                        if self.peek() == &Tok::RBracket {
                            break;
                        }
                        elems.push(self.expr()?);
                    }
                    self.expect(Tok::RBracket)?;
                    ExprKind::ArrayLit(elems)
                }
            }
            t => {
                let msg = format!("expected expression, found {}", t.describe());
                self.diags.err(span, "E0102", msg);
                return Err(Bail);
            }
        };
        Ok(self.mk(kind, span))
    }
}
