use crate::diag::Span;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntTy {
    pub signed: bool,
    pub bits: u32,
}

impl IntTy {
    pub fn min(self) -> i128 {
        if self.signed { -(1i128 << (self.bits - 1)) } else { 0 }
    }
    pub fn max(self) -> i128 {
        if self.signed { (1i128 << (self.bits - 1)) - 1 } else { (1i128 << self.bits) - 1 }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Ty {
    Int(IntTy),
    F32,
    F64,
    Bool,
    Unit,
    Array(Box<Ty>, u64),
    /// Poison type after an error; suppresses cascading diagnostics.
    Err,
}

pub const I64: Ty = Ty::Int(IntTy { signed: true, bits: 64 });

impl Ty {
    pub fn from_name(s: &str) -> Option<Ty> {
        let int = |signed, bits| Some(Ty::Int(IntTy { signed, bits }));
        match s {
            "i8" => int(true, 8),
            "i16" => int(true, 16),
            "i32" => int(true, 32),
            "i64" => int(true, 64),
            "u8" => int(false, 8),
            "u16" => int(false, 16),
            "u32" => int(false, 32),
            "u64" => int(false, 64),
            "f32" => Some(Ty::F32),
            "f64" => Some(Ty::F64),
            "bool" => Some(Ty::Bool),
            _ => None,
        }
    }
    pub fn is_float(&self) -> bool {
        matches!(self, Ty::F32 | Ty::F64)
    }
    pub fn is_err(&self) -> bool {
        matches!(self, Ty::Err)
    }
}

impl std::fmt::Display for Ty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Ty::Int(i) => write!(f, "{}{}", if i.signed { "i" } else { "u" }, i.bits),
            Ty::F32 => write!(f, "f32"),
            Ty::F64 => write!(f, "f64"),
            Ty::Bool => write!(f, "bool"),
            Ty::Unit => write!(f, "()"),
            Ty::Array(e, n) => write!(f, "[{e}; {n}]"),
            Ty::Err => write!(f, "{{error}}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add, Sub, Mul, Div, Rem,
    And, Or, Xor, Shl, Shr,
    Eq, Ne, Lt, Le, Gt, Ge,
    LAnd, LOr,
}

impl BinOp {
    pub fn is_cmp(self) -> bool {
        matches!(self, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge)
    }
    pub fn sym(self) -> &'static str {
        use BinOp::*;
        match self {
            Add => "+", Sub => "-", Mul => "*", Div => "/", Rem => "%",
            And => "&", Or => "|", Xor => "^", Shl => "<<", Shr => ">>",
            Eq => "==", Ne => "!=", Lt => "<", Le => "<=", Gt => ">", Ge => ">=",
            LAnd => "&&", LOr => "||",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
}

/// Variable identity assigned by the checker; codegen maps it to a stack slot.
pub type VarId = u32;

#[derive(Clone, Debug)]
pub enum ExprKind {
    /// Integer literal with optional suffix type.
    Int(u128, Option<Ty>),
    Float(f64, Option<Ty>),
    Bool(bool),
    Var(String, VarId),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Cast(Box<Expr>, Ty),
    Call(String, Vec<Expr>),
    Index(Box<Expr>, Box<Expr>),
    ArrayLit(Vec<Expr>),
    ArrayRepeat(Box<Expr>, u64),
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
    /// Filled in by the checker.
    pub ty: Ty,
}

impl Expr {
    pub fn new(kind: ExprKind, span: Span) -> Self {
        Expr { kind, span, ty: Ty::Err }
    }
}

#[derive(Clone, Debug)]
pub enum StmtKind {
    Let { name: String, id: VarId, mutable: bool, ty: Option<Ty>, init: Expr },
    Assign { target: Expr, value: Expr },
    If { cond: Expr, then: Block, els: Option<Block> },
    While { cond: Expr, body: Block },
    Break,
    Continue,
    Ret(Option<Expr>),
    Expr(Expr),
    Block(Block),
}

#[derive(Clone, Debug)]
pub struct Stmt {
    pub kind: StmtKind,
    pub span: Span,
}

#[derive(Clone, Debug, Default)]
pub struct Block {
    pub stmts: Vec<Stmt>,
}

#[derive(Clone, Debug)]
pub struct Param {
    pub name: String,
    pub id: VarId,
    pub ty: Ty,
    pub span: Span,
}

#[derive(Clone, Debug)]
pub struct Func {
    pub name: String,
    pub params: Vec<Param>,
    pub ret: Ty,
    /// None for `ext fn` (C ABI import).
    pub body: Option<Block>,
    pub span: Span,
}

#[derive(Clone, Debug, Default)]
pub struct Module {
    pub funcs: Vec<Func>,
}
