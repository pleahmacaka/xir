//! Lowering of a checked Xir module to LLVM IR.
//! Safety policy: overflow, division, shift, cast and bounds checks are always
//! emitted; LLVM removes the ones it proves unnecessary.

use crate::ast::*;
use crate::llvm::cstr;
use crate::target::Target;
use llvm_sys::core::*;
use llvm_sys::debuginfo::*;
use llvm_sys::prelude::*;
use llvm_sys::target::*;
use llvm_sys::{LLVMAttributeFunctionIndex, LLVMAttributeReturnIndex, LLVMIntPredicate, LLVMLinkage, LLVMModuleFlagBehavior, LLVMRealPredicate, LLVMUnnamedAddr};
use std::collections::HashMap;
use std::ffi::c_uint;

/// Runtime trap kinds, reported as `R000k`.
#[derive(Clone, Copy)]
#[repr(u32)]
pub enum Trap {
    Overflow = 1,
    DivZero = 2,
    Bounds = 3,
    Shift = 4,
    Cast = 5,
}

pub const ENTRY_SYMBOL: &str = "xir_main";
pub const TRAP_SYMBOL: &str = "xir_rt_trap";

type Fn = (LLVMValueRef, LLVMTypeRef);

pub struct Codegen {
    ctx: LLVMContextRef,
    pub module: LLVMModuleRef,
    b: LLVMBuilderRef,
    alloca_b: LLVMBuilderRef,
    td: LLVMTargetDataRef,
    dib: LLVMDIBuilderRef,
    di_file: LLVMMetadataRef,
    scope: LLVMMetadataRef,
    funcs: HashMap<String, Fn>,
    trap: Fn,
    file_str: LLVMValueRef,
    vars: HashMap<VarId, (LLVMValueRef, LLVMTypeRef)>,
    loops: Vec<(LLVMBasicBlockRef, LLVMBasicBlockRef)>,
    cur_fn: LLVMValueRef,
}

/// Emit `m` into a new module owned by `ctx`. The caller runs verification and passes.
pub fn emit(m: &Module, src_name: &str, src_dir: &str, trap_path: &str, target: &Target, td: LLVMTargetDataRef, ctx: LLVMContextRef) -> LLVMModuleRef {
    unsafe {
        let module = LLVMModuleCreateWithNameInContext(cstr(src_name).as_ptr(), ctx);
        LLVMSetTarget(module, cstr(&target.triple).as_ptr());
        let dl = LLVMCopyStringRepOfTargetData(td);
        LLVMSetDataLayout(module, dl);
        LLVMDisposeMessage(dl);

        let dib = LLVMCreateDIBuilder(module);
        let di_file = LLVMDIBuilderCreateFile(dib, src_name.as_ptr().cast(), src_name.len(), src_dir.as_ptr().cast(), src_dir.len());
        let producer = concat!("xir ", env!("CARGO_PKG_VERSION"));
        LLVMDIBuilderCreateCompileUnit(
            dib,
            LLVMDWARFSourceLanguage::LLVMDWARFSourceLanguageC,
            di_file,
            producer.as_ptr().cast(),
            producer.len(),
            1,
            std::ptr::null(),
            0,
            0,
            std::ptr::null(),
            0,
            LLVMDWARFEmissionKind::LLVMDWARFEmissionKindFull,
            0,
            0,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
        );
        let i32t = LLVMInt32TypeInContext(ctx);
        let flag = |k: &str, v: u64| {
            let md = LLVMValueAsMetadata(LLVMConstInt(i32t, v, 0));
            LLVMAddModuleFlag(module, LLVMModuleFlagBehavior::LLVMModuleFlagBehaviorWarning, k.as_ptr().cast(), k.len(), md);
        };
        flag("Debug Info Version", LLVMDebugMetadataVersion() as u64);
        flag("Dwarf Version", 5);

        let mut cg = Codegen {
            ctx,
            module,
            b: LLVMCreateBuilderInContext(ctx),
            alloca_b: LLVMCreateBuilderInContext(ctx),
            td,
            dib,
            di_file,
            scope: std::ptr::null_mut(),
            funcs: HashMap::new(),
            trap: (std::ptr::null_mut(), std::ptr::null_mut()),
            file_str: std::ptr::null_mut(),
            vars: HashMap::new(),
            loops: Vec::new(),
            cur_fn: std::ptr::null_mut(),
        };
        cg.declare_runtime(trap_path);
        for f in &m.funcs {
            cg.declare(f, target);
        }
        for f in &m.funcs {
            if let Some(body) = &f.body {
                cg.define(f, body);
            }
        }
        LLVMDIBuilderFinalize(dib);
        LLVMDisposeDIBuilder(dib);
        LLVMDisposeBuilder(cg.b);
        LLVMDisposeBuilder(cg.alloca_b);
        module
    }
}

impl Codegen {
    // ---------- types and attributes ----------

    fn ty(&self, t: &Ty) -> LLVMTypeRef {
        unsafe {
            match t {
                Ty::Int(i) => LLVMIntTypeInContext(self.ctx, i.bits),
                Ty::F32 => LLVMFloatTypeInContext(self.ctx),
                Ty::F64 => LLVMDoubleTypeInContext(self.ctx),
                Ty::Bool => LLVMInt1TypeInContext(self.ctx),
                Ty::Unit => LLVMVoidTypeInContext(self.ctx),
                Ty::Array(e, n) => LLVMArrayType2(self.ty(e), *n),
                Ty::Err => unreachable!("codegen on unchecked module"),
            }
        }
    }

    fn i64t(&self) -> LLVMTypeRef {
        unsafe { LLVMInt64TypeInContext(self.ctx) }
    }

    fn enum_attr(&self, f: LLVMValueRef, idx: c_uint, name: &str) {
        unsafe {
            let kind = LLVMGetEnumAttributeKindForName(name.as_ptr().cast(), name.len());
            assert!(kind != 0, "unknown attribute {name}");
            LLVMAddAttributeAtIndex(f, idx, LLVMCreateEnumAttribute(self.ctx, kind, 0));
        }
    }

    fn str_attr(&self, f: LLVMValueRef, k: &str, v: &str) {
        unsafe {
            let a = LLVMCreateStringAttribute(self.ctx, k.as_ptr().cast(), k.len() as u32, v.as_ptr().cast(), v.len() as u32);
            LLVMAddAttributeAtIndex(f, LLVMAttributeFunctionIndex, a);
        }
    }

    /// C ABI extension attributes for small integer and bool values.
    fn ext_attr(&self, f: LLVMValueRef, idx: c_uint, t: &Ty) {
        match t {
            Ty::Int(i) if i.bits < 32 => self.enum_attr(f, idx, if i.signed { "signext" } else { "zeroext" }),
            Ty::Bool => self.enum_attr(f, idx, "zeroext"),
            _ => {}
        }
    }

    // ---------- declarations ----------

    /// `path` is the source path as given at build time; runtime traps report it.
    fn declare_runtime(&mut self, path: &str) {
        unsafe {
            let i32t = LLVMInt32TypeInContext(self.ctx);
            let ptr = LLVMPointerTypeInContext(self.ctx, 0);
            let mut params = [i32t, ptr, i32t, i32t];
            let fty = LLVMFunctionType(LLVMVoidTypeInContext(self.ctx), params.as_mut_ptr(), 4, 0);
            let f = LLVMAddFunction(self.module, cstr(TRAP_SYMBOL).as_ptr(), fty);
            for a in ["noreturn", "nounwind", "cold"] {
                self.enum_attr(f, LLVMAttributeFunctionIndex, a);
            }
            self.trap = (f, fty);

            let s = LLVMConstStringInContext(self.ctx, path.as_ptr().cast(), path.len() as u32, 0);
            let g = LLVMAddGlobal(self.module, LLVMTypeOf(s), cstr("xir.file").as_ptr());
            LLVMSetInitializer(g, s);
            LLVMSetGlobalConstant(g, 1);
            LLVMSetLinkage(g, LLVMLinkage::LLVMPrivateLinkage);
            LLVMSetUnnamedAddress(g, LLVMUnnamedAddr::LLVMGlobalUnnamedAddr);
            self.file_str = g;
        }
    }

    fn declare(&mut self, f: &Func, target: &Target) {
        unsafe {
            let mut params: Vec<LLVMTypeRef> = f.params.iter().map(|p| self.ty(&p.ty)).collect();
            let fty = LLVMFunctionType(self.ty(&f.ret), params.as_mut_ptr(), params.len() as u32, 0);
            let sym = if f.body.is_some() && f.name == "main" { ENTRY_SYMBOL } else { &f.name };
            let fv = LLVMAddFunction(self.module, cstr(sym).as_ptr(), fty);
            if f.body.is_some() {
                if f.name != "main" {
                    LLVMSetLinkage(fv, LLVMLinkage::LLVMInternalLinkage);
                }
                self.enum_attr(fv, LLVMAttributeFunctionIndex, "nounwind");
                self.str_attr(fv, "target-cpu", &target.cpu);
                if !target.features.is_empty() {
                    self.str_attr(fv, "target-features", &target.features);
                }
            } else {
                for (i, p) in f.params.iter().enumerate() {
                    self.ext_attr(fv, i as c_uint + 1, &p.ty);
                }
                self.ext_attr(fv, LLVMAttributeReturnIndex, &f.ret);
            }
            self.funcs.insert(f.name.clone(), (fv, fty));
        }
    }

    // ---------- function bodies ----------

    fn define(&mut self, f: &Func, body: &Block) {
        unsafe {
            let (fv, _) = self.funcs[&f.name];
            self.cur_fn = fv;
            self.vars.clear();
            let mut no_params: [LLVMMetadataRef; 0] = [];
            let sub_ty = LLVMDIBuilderCreateSubroutineType(self.dib, self.di_file, no_params.as_mut_ptr(), 0, LLVMDIFlagZero);
            let linkage = if f.name == "main" { ENTRY_SYMBOL } else { &f.name };
            let sp = LLVMDIBuilderCreateFunction(
                self.dib,
                self.di_file,
                f.name.as_ptr().cast(),
                f.name.len(),
                linkage.as_ptr().cast(),
                linkage.len(),
                self.di_file,
                f.span.line,
                sub_ty,
                (f.name != "main") as i32,
                1,
                f.span.line,
                LLVMDIFlagZero,
                1,
            );
            LLVMSetSubprogram(fv, sp);
            self.scope = sp;

            let entry = LLVMAppendBasicBlockInContext(self.ctx, fv, cstr("entry").as_ptr());
            let start = LLVMAppendBasicBlockInContext(self.ctx, fv, cstr("start").as_ptr());
            LLVMPositionBuilderAtEnd(self.alloca_b, entry);
            LLVMPositionBuilderAtEnd(self.b, start);
            self.set_loc(f.span.line, f.span.col);
            for (i, p) in f.params.iter().enumerate() {
                let slot = self.alloca(&p.ty, &p.name);
                LLVMBuildStore(self.b, LLVMGetParam(fv, i as u32), slot);
                self.vars.insert(p.id, (slot, self.ty(&p.ty)));
            }
            self.block(body);
            if !self.terminated() {
                if f.ret == Ty::Unit {
                    LLVMBuildRetVoid(self.b);
                } else {
                    // the checker proved every path returns
                    LLVMBuildUnreachable(self.b);
                }
            }
            LLVMBuildBr(self.alloca_b, start);
        }
    }

    fn set_loc(&self, line: u32, col: u32) {
        unsafe {
            let loc = LLVMDIBuilderCreateDebugLocation(self.ctx, line, col, self.scope, std::ptr::null_mut());
            LLVMSetCurrentDebugLocation2(self.b, loc);
        }
    }

    fn alloca(&self, t: &Ty, name: &str) -> LLVMValueRef {
        unsafe { LLVMBuildAlloca(self.alloca_b, self.ty(t), cstr(name).as_ptr()) }
    }

    fn terminated(&self) -> bool {
        unsafe { !LLVMGetBasicBlockTerminator(LLVMGetInsertBlock(self.b)).is_null() }
    }

    fn new_block(&self, name: &str) -> LLVMBasicBlockRef {
        unsafe { LLVMAppendBasicBlockInContext(self.ctx, self.cur_fn, cstr(name).as_ptr()) }
    }

    fn goto(&self, bb: LLVMBasicBlockRef) {
        unsafe {
            if !self.terminated() {
                LLVMBuildBr(self.b, bb);
            }
            LLVMPositionBuilderAtEnd(self.b, bb);
        }
    }

    fn block(&mut self, b: &Block) {
        for s in &b.stmts {
            if self.terminated() {
                // code after ret/break/continue: emit into an unreachable block
                let dead = self.new_block("dead");
                unsafe { LLVMPositionBuilderAtEnd(self.b, dead) };
            }
            self.set_loc(s.span.line, s.span.col);
            self.stmt(s);
        }
    }

    fn stmt(&mut self, s: &Stmt) {
        unsafe {
            match &s.kind {
                StmtKind::Let { name, id, ty: _, init, .. } => {
                    let t = init.ty.clone();
                    let slot = self.alloca(&t, name);
                    if matches!(t, Ty::Array(..)) {
                        self.store_array(init, slot);
                    } else {
                        let v = self.expr(init);
                        LLVMBuildStore(self.b, v, slot);
                    }
                    self.vars.insert(*id, (slot, self.ty(&t)));
                }
                StmtKind::Assign { target, value } => {
                    if let Ty::Array(..) = &target.ty {
                        // build into a temporary first: the value may read the target
                        let tmp = self.alloca(&target.ty, "tmp");
                        self.store_array(value, tmp);
                        let (dst, lt) = self.place(target);
                        self.copy(dst, tmp, lt);
                    } else {
                        let v = self.expr(value);
                        let (dst, _) = self.place(target);
                        LLVMBuildStore(self.b, v, dst);
                    }
                }
                StmtKind::If { cond, then, els } => {
                    let c = self.expr(cond);
                    let then_bb = self.new_block("then");
                    let end_bb = self.new_block("endif");
                    let else_bb = if els.is_some() { self.new_block("else") } else { end_bb };
                    LLVMBuildCondBr(self.b, c, then_bb, else_bb);
                    LLVMPositionBuilderAtEnd(self.b, then_bb);
                    self.block(then);
                    self.goto_or_skip(end_bb);
                    if let Some(e) = els {
                        LLVMPositionBuilderAtEnd(self.b, else_bb);
                        self.block(e);
                        self.goto_or_skip(end_bb);
                    }
                    LLVMMoveBasicBlockAfter(end_bb, LLVMGetLastBasicBlock(self.cur_fn));
                    LLVMPositionBuilderAtEnd(self.b, end_bb);
                }
                StmtKind::While { cond, body } => {
                    let cond_bb = self.new_block("while.cond");
                    let body_bb = self.new_block("while.body");
                    let end_bb = self.new_block("while.end");
                    self.goto(cond_bb);
                    let c = self.expr(cond);
                    LLVMBuildCondBr(self.b, c, body_bb, end_bb);
                    LLVMPositionBuilderAtEnd(self.b, body_bb);
                    self.loops.push((cond_bb, end_bb));
                    self.block(body);
                    self.loops.pop();
                    self.goto_or_skip(cond_bb);
                    LLVMMoveBasicBlockAfter(end_bb, LLVMGetLastBasicBlock(self.cur_fn));
                    LLVMPositionBuilderAtEnd(self.b, end_bb);
                }
                StmtKind::Break => {
                    let (_, end) = *self.loops.last().unwrap();
                    LLVMBuildBr(self.b, end);
                }
                StmtKind::Continue => {
                    let (cond, _) = *self.loops.last().unwrap();
                    LLVMBuildBr(self.b, cond);
                }
                StmtKind::Ret(v) => match v {
                    Some(e) => {
                        let v = self.expr(e);
                        LLVMBuildRet(self.b, v);
                    }
                    None => {
                        LLVMBuildRetVoid(self.b);
                    }
                },
                StmtKind::Expr(e) => {
                    self.expr(e);
                }
                StmtKind::Block(b) => self.block(b),
            }
        }
    }

    fn goto_or_skip(&self, bb: LLVMBasicBlockRef) {
        if !self.terminated() {
            unsafe { LLVMBuildBr(self.b, bb) };
        }
    }

    // ---------- checks ----------

    /// Continue only if `ok` is true; otherwise call the runtime trap (noreturn).
    fn guard(&self, ok: LLVMValueRef, kind: Trap, line: u32, col: u32) {
        unsafe {
            if !LLVMIsAConstantInt(ok).is_null() && LLVMConstIntGetZExtValue(ok) == 1 {
                return;
            }
            let trap_bb = self.new_block("trap");
            let cont_bb = self.new_block("cont");
            LLVMBuildCondBr(self.b, ok, cont_bb, trap_bb);
            LLVMPositionBuilderAtEnd(self.b, trap_bb);
            self.set_loc(line, col);
            let i32t = LLVMInt32TypeInContext(self.ctx);
            let mut args = [
                LLVMConstInt(i32t, kind as u64, 0),
                self.file_str,
                LLVMConstInt(i32t, line as u64, 0),
                LLVMConstInt(i32t, col as u64, 0),
            ];
            LLVMBuildCall2(self.b, self.trap.1, self.trap.0, args.as_mut_ptr(), 4, cstr("").as_ptr());
            LLVMBuildUnreachable(self.b);
            LLVMPositionBuilderAtEnd(self.b, cont_bb);
        }
    }

    fn intrinsic(&self, name: &str, tys: &mut [LLVMTypeRef]) -> Fn {
        unsafe {
            let id = LLVMLookupIntrinsicID(name.as_ptr().cast(), name.len());
            assert!(id != 0, "unknown intrinsic {name}");
            let f = LLVMGetIntrinsicDeclaration(self.module, id, tys.as_mut_ptr(), tys.len());
            let fty = LLVMIntrinsicGetType(self.ctx, id, tys.as_mut_ptr(), tys.len());
            (f, fty)
        }
    }

    fn call(&self, f: Fn, args: &mut [LLVMValueRef]) -> LLVMValueRef {
        unsafe { LLVMBuildCall2(self.b, f.1, f.0, args.as_mut_ptr(), args.len() as u32, cstr("").as_ptr()) }
    }

    /// Checked add/sub/mul through `llvm.*.with.overflow`.
    fn checked_arith(&self, op: &str, it: IntTy, l: LLVMValueRef, r: LLVMValueRef, e: &Expr) -> LLVMValueRef {
        unsafe {
            let name = format!("llvm.{}{}.with.overflow", if it.signed { "s" } else { "u" }, op);
            let f = self.intrinsic(&name, &mut [LLVMTypeOf(l)]);
            let res = self.call(f, &mut [l, r]);
            let v = LLVMBuildExtractValue(self.b, res, 0, cstr("").as_ptr());
            let of = LLVMBuildExtractValue(self.b, res, 1, cstr("").as_ptr());
            let ok = LLVMBuildNot(self.b, of, cstr("").as_ptr());
            self.guard(ok, Trap::Overflow, e.span.line, e.span.col);
            v
        }
    }

    fn icmp(&self, p: LLVMIntPredicate, a: LLVMValueRef, b: LLVMValueRef) -> LLVMValueRef {
        unsafe { LLVMBuildICmp(self.b, p, a, b, cstr("").as_ptr()) }
    }

    fn fcmp(&self, p: LLVMRealPredicate, a: LLVMValueRef, b: LLVMValueRef) -> LLVMValueRef {
        unsafe { LLVMBuildFCmp(self.b, p, a, b, cstr("").as_ptr()) }
    }

    fn and(&self, a: LLVMValueRef, b: LLVMValueRef) -> LLVMValueRef {
        unsafe { LLVMBuildAnd(self.b, a, b, cstr("").as_ptr()) }
    }

    fn const_int(&self, t: LLVMTypeRef, bits: u32, v: i128) -> LLVMValueRef {
        let mask: u128 = if bits >= 128 { u128::MAX } else { (1u128 << bits) - 1 };
        unsafe { LLVMConstInt(t, ((v as u128) & mask) as u64, 0) }
    }

    // ---------- places (variables and array elements) ----------

    fn place(&mut self, e: &Expr) -> (LLVMValueRef, LLVMTypeRef) {
        unsafe {
            match &e.kind {
                ExprKind::Var(_, id) => self.vars[id],
                ExprKind::Index(base, idx) => {
                    let (bp, bt) = self.place(base);
                    let Ty::Array(_, n) = &base.ty else { unreachable!() };
                    let i = self.expr(idx);
                    let Ty::Int(it) = idx.ty else { unreachable!() };
                    let i64t = self.i64t();
                    let i = if it.bits == 64 {
                        i
                    } else if it.signed {
                        LLVMBuildSExt(self.b, i, i64t, cstr("").as_ptr())
                    } else {
                        LLVMBuildZExt(self.b, i, i64t, cstr("").as_ptr())
                    };
                    // unsigned compare also rejects negative indices
                    let ok = self.icmp(LLVMIntPredicate::LLVMIntULT, i, LLVMConstInt(i64t, *n, 0));
                    self.guard(ok, Trap::Bounds, e.span.line, e.span.col);
                    let mut ix = [LLVMConstInt(i64t, 0, 0), i];
                    let p = LLVMBuildInBoundsGEP2(self.b, bt, bp, ix.as_mut_ptr(), 2, cstr("").as_ptr());
                    (p, self.ty(&e.ty))
                }
                _ => unreachable!("checker guarantees place expressions"),
            }
        }
    }

    fn copy(&self, dst: LLVMValueRef, src: LLVMValueRef, t: LLVMTypeRef) {
        unsafe {
            let size = LLVMConstInt(self.i64t(), LLVMABISizeOfType(self.td, t), 0);
            let align = LLVMABIAlignmentOfType(self.td, t);
            LLVMBuildMemMove(self.b, dst, align, src, align, size);
        }
    }

    /// Write an array-typed expression into memory at `dst`.
    fn store_array(&mut self, e: &Expr, dst: LLVMValueRef) {
        unsafe {
            let at = self.ty(&e.ty);
            let Ty::Array(elem, n) = &e.ty else { unreachable!() };
            let et = self.ty(elem);
            let i64t = self.i64t();
            let elem_ptr = |cg: &Self, i: LLVMValueRef| {
                let mut ix = [LLVMConstInt(i64t, 0, 0), i];
                LLVMBuildInBoundsGEP2(cg.b, at, dst, ix.as_mut_ptr(), 2, cstr("").as_ptr())
            };
            match &e.kind {
                ExprKind::ArrayLit(elems) => {
                    for (i, el) in elems.iter().enumerate() {
                        let p = elem_ptr(self, LLVMConstInt(i64t, i as u64, 0));
                        if matches!(el.ty, Ty::Array(..)) {
                            self.store_array(el, p);
                        } else {
                            let v = self.expr(el);
                            LLVMBuildStore(self.b, v, p);
                        }
                    }
                }
                ExprKind::ArrayRepeat(v, _) => {
                    let n = *n;
                    let (val, tmp) = if matches!(v.ty, Ty::Array(..)) {
                        let tmp = self.alloca(&v.ty, "rep");
                        self.store_array(v, tmp);
                        (std::ptr::null_mut(), tmp)
                    } else {
                        (self.expr(v), std::ptr::null_mut())
                    };
                    if !val.is_null() && LLVMIsNull(val) != 0 {
                        let size = LLVMConstInt(i64t, LLVMABISizeOfType(self.td, at), 0);
                        let zero = LLVMConstInt(LLVMInt8TypeInContext(self.ctx), 0, 0);
                        LLVMBuildMemSet(self.b, dst, zero, size, LLVMABIAlignmentOfType(self.td, at));
                        return;
                    }
                    let pre = LLVMGetInsertBlock(self.b);
                    let body = self.new_block("rep.body");
                    let end = self.new_block("rep.end");
                    LLVMBuildBr(self.b, body);
                    LLVMPositionBuilderAtEnd(self.b, body);
                    let i = LLVMBuildPhi(self.b, i64t, cstr("i").as_ptr());
                    let p = elem_ptr(self, i);
                    if val.is_null() {
                        self.copy(p, tmp, et);
                    } else {
                        LLVMBuildStore(self.b, val, p);
                    }
                    let next = LLVMBuildNUWAdd(self.b, i, LLVMConstInt(i64t, 1, 0), cstr("").as_ptr());
                    let more = self.icmp(LLVMIntPredicate::LLVMIntULT, next, LLVMConstInt(i64t, n, 0));
                    LLVMBuildCondBr(self.b, more, body, end);
                    let mut vals = [LLVMConstInt(i64t, 0, 0), next];
                    let mut bbs = [pre, body];
                    LLVMAddIncoming(i, vals.as_mut_ptr(), bbs.as_mut_ptr(), 2);
                    LLVMPositionBuilderAtEnd(self.b, end);
                }
                ExprKind::Var(..) | ExprKind::Index(..) => {
                    let (src, _) = self.place(e);
                    self.copy(dst, src, at);
                }
                _ => unreachable!("checker limits array expressions"),
            }
        }
    }

    // ---------- expressions ----------

    fn expr(&mut self, e: &Expr) -> LLVMValueRef {
        unsafe {
            let t = self.ty(&e.ty);
            let n = cstr("");
            let nm = n.as_ptr();
            match &e.kind {
                ExprKind::Int(v, _) => match &e.ty {
                    Ty::Int(it) => self.const_int(t, it.bits, *v as i128),
                    _ => LLVMConstReal(t, *v as f64),
                },
                ExprKind::Float(v, _) => LLVMConstReal(t, *v),
                ExprKind::Bool(v) => LLVMConstInt(t, *v as u64, 0),
                ExprKind::Var(..) | ExprKind::Index(..) => {
                    let (p, pt) = self.place(e);
                    LLVMBuildLoad2(self.b, pt, p, nm)
                }
                ExprKind::Unary(UnOp::Neg, inner) => match (&inner.kind, &e.ty) {
                    (ExprKind::Int(v, _), Ty::Int(it)) => self.const_int(t, it.bits, -(*v as i128)),
                    (ExprKind::Int(v, _), _) => LLVMConstReal(t, -(*v as f64)),
                    (_, Ty::Int(it)) => {
                        let x = self.expr(inner);
                        self.checked_arith("sub", *it, LLVMConstInt(t, 0, 0), x, e)
                    }
                    _ => {
                        let x = self.expr(inner);
                        LLVMBuildFNeg(self.b, x, nm)
                    }
                },
                ExprKind::Unary(UnOp::Not, inner) => {
                    let x = self.expr(inner);
                    LLVMBuildNot(self.b, x, nm)
                }
                ExprKind::Binary(op, l, r) => self.binary(*op, l, r, e),
                ExprKind::Cast(inner, to) => {
                    let x = self.expr(inner);
                    self.cast(x, &inner.ty, to, e)
                }
                ExprKind::Call(name, args) => {
                    let f = self.funcs[name];
                    let mut vals: Vec<LLVMValueRef> = args.iter().map(|a| self.expr(a)).collect();
                    self.call(f, &mut vals)
                }
                ExprKind::ArrayLit(_) | ExprKind::ArrayRepeat(..) => unreachable!("array value in scalar context"),
            }
        }
    }

    fn binary(&mut self, op: BinOp, l: &Expr, r: &Expr, e: &Expr) -> LLVMValueRef {
        unsafe {
            let nm = c"".as_ptr();
            if matches!(op, BinOp::LAnd | BinOp::LOr) {
                let lv = self.expr(l);
                let lhs_bb = LLVMGetInsertBlock(self.b);
                let rhs_bb = self.new_block("sc.rhs");
                let end_bb = self.new_block("sc.end");
                if op == BinOp::LAnd {
                    LLVMBuildCondBr(self.b, lv, rhs_bb, end_bb);
                } else {
                    LLVMBuildCondBr(self.b, lv, end_bb, rhs_bb);
                }
                LLVMPositionBuilderAtEnd(self.b, rhs_bb);
                let rv = self.expr(r);
                let rhs_end = LLVMGetInsertBlock(self.b);
                LLVMBuildBr(self.b, end_bb);
                LLVMPositionBuilderAtEnd(self.b, end_bb);
                let phi = LLVMBuildPhi(self.b, LLVMInt1TypeInContext(self.ctx), nm);
                let short = LLVMConstInt(LLVMInt1TypeInContext(self.ctx), (op == BinOp::LOr) as u64, 0);
                let mut vals = [short, rv];
                let mut bbs = [lhs_bb, rhs_end];
                LLVMAddIncoming(phi, vals.as_mut_ptr(), bbs.as_mut_ptr(), 2);
                return phi;
            }
            let a = self.expr(l);
            let b = self.expr(r);
            self.set_loc(e.span.line, e.span.col);
            use BinOp::*;
            match &l.ty {
                Ty::Int(it) => {
                    let it = *it;
                    let t = self.ty(&l.ty);
                    let s = it.signed;
                    use LLVMIntPredicate::*;
                    match op {
                        Add => self.checked_arith("add", it, a, b, e),
                        Sub => self.checked_arith("sub", it, a, b, e),
                        Mul => self.checked_arith("mul", it, a, b, e),
                        Div | Rem => {
                            let nz = self.icmp(LLVMIntNE, b, LLVMConstInt(t, 0, 0));
                            self.guard(nz, Trap::DivZero, e.span.line, e.span.col);
                            if s {
                                let is_min = self.icmp(LLVMIntEQ, a, self.const_int(t, it.bits, it.min()));
                                let is_m1 = self.icmp(LLVMIntEQ, b, self.const_int(t, it.bits, -1));
                                let bad = self.and(is_min, is_m1);
                                let ok = LLVMBuildNot(self.b, bad, nm);
                                self.guard(ok, Trap::Overflow, e.span.line, e.span.col);
                            }
                            match (op, s) {
                                (Div, true) => LLVMBuildSDiv(self.b, a, b, nm),
                                (Div, false) => LLVMBuildUDiv(self.b, a, b, nm),
                                (_, true) => LLVMBuildSRem(self.b, a, b, nm),
                                (_, false) => LLVMBuildURem(self.b, a, b, nm),
                            }
                        }
                        Shl | Shr => {
                            let ok = self.icmp(LLVMIntULT, b, LLVMConstInt(t, it.bits as u64, 0));
                            self.guard(ok, Trap::Shift, e.span.line, e.span.col);
                            match (op, s) {
                                (Shl, _) => LLVMBuildShl(self.b, a, b, nm),
                                (_, true) => LLVMBuildAShr(self.b, a, b, nm),
                                (_, false) => LLVMBuildLShr(self.b, a, b, nm),
                            }
                        }
                        And => LLVMBuildAnd(self.b, a, b, nm),
                        Or => LLVMBuildOr(self.b, a, b, nm),
                        Xor => LLVMBuildXor(self.b, a, b, nm),
                        Eq => self.icmp(LLVMIntEQ, a, b),
                        Ne => self.icmp(LLVMIntNE, a, b),
                        Lt => self.icmp(if s { LLVMIntSLT } else { LLVMIntULT }, a, b),
                        Le => self.icmp(if s { LLVMIntSLE } else { LLVMIntULE }, a, b),
                        Gt => self.icmp(if s { LLVMIntSGT } else { LLVMIntUGT }, a, b),
                        Ge => self.icmp(if s { LLVMIntSGE } else { LLVMIntUGE }, a, b),
                        LAnd | LOr => unreachable!(),
                    }
                }
                Ty::F32 | Ty::F64 => {
                    use LLVMRealPredicate::*;
                    match op {
                        Add => LLVMBuildFAdd(self.b, a, b, nm),
                        Sub => LLVMBuildFSub(self.b, a, b, nm),
                        Mul => LLVMBuildFMul(self.b, a, b, nm),
                        Div => LLVMBuildFDiv(self.b, a, b, nm),
                        Rem => LLVMBuildFRem(self.b, a, b, nm),
                        Eq => self.fcmp(LLVMRealOEQ, a, b),
                        Ne => self.fcmp(LLVMRealUNE, a, b),
                        Lt => self.fcmp(LLVMRealOLT, a, b),
                        Le => self.fcmp(LLVMRealOLE, a, b),
                        Gt => self.fcmp(LLVMRealOGT, a, b),
                        Ge => self.fcmp(LLVMRealOGE, a, b),
                        _ => unreachable!(),
                    }
                }
                Ty::Bool => match op {
                    And => LLVMBuildAnd(self.b, a, b, nm),
                    Or => LLVMBuildOr(self.b, a, b, nm),
                    Xor | Ne => LLVMBuildXor(self.b, a, b, nm),
                    Eq => self.icmp(LLVMIntPredicate::LLVMIntEQ, a, b),
                    _ => unreachable!(),
                },
                _ => unreachable!(),
            }
        }
    }

    /// `as`: widening and int->float are free; anything that can lose the value is checked.
    fn cast(&mut self, x: LLVMValueRef, from: &Ty, to: &Ty, e: &Expr) -> LLVMValueRef {
        unsafe {
            let nm = c"".as_ptr();
            let tt = self.ty(to);
            let (line, col) = (e.span.line, e.span.col);
            if from == to {
                return x;
            }
            match (from, to) {
                (Ty::Bool, Ty::Int(_)) => LLVMBuildZExt(self.b, x, tt, nm),
                (Ty::Int(f), Ty::Int(t)) => {
                    let ft = self.ty(from);
                    let r = if t.bits < f.bits {
                        LLVMBuildTrunc(self.b, x, tt, nm)
                    } else if t.bits > f.bits {
                        if f.signed { LLVMBuildSExt(self.b, x, tt, nm) } else { LLVMBuildZExt(self.b, x, tt, nm) }
                    } else {
                        x
                    };
                    let mut ok = LLVMConstInt(LLVMInt1TypeInContext(self.ctx), 1, 0);
                    if t.bits < f.bits {
                        let back = if t.signed { LLVMBuildSExt(self.b, r, ft, nm) } else { LLVMBuildZExt(self.b, r, ft, nm) };
                        ok = self.icmp(LLVMIntPredicate::LLVMIntEQ, back, x);
                    }
                    if f.signed && !t.signed {
                        let nonneg = self.icmp(LLVMIntPredicate::LLVMIntSGE, x, LLVMConstInt(ft, 0, 0));
                        ok = self.and(ok, nonneg);
                    }
                    if !f.signed && t.signed {
                        let nonneg = self.icmp(LLVMIntPredicate::LLVMIntSGE, r, LLVMConstInt(tt, 0, 0));
                        ok = self.and(ok, nonneg);
                    }
                    self.guard(ok, Trap::Cast, line, col);
                    r
                }
                (Ty::Int(f), Ty::F32 | Ty::F64) => {
                    if f.signed { LLVMBuildSIToFP(self.b, x, tt, nm) } else { LLVMBuildUIToFP(self.b, x, tt, nm) }
                }
                (Ty::F32, Ty::F64) => LLVMBuildFPExt(self.b, x, tt, nm),
                (Ty::F64, Ty::F32) => LLVMBuildFPTrunc(self.b, x, tt, nm),
                (Ty::F32 | Ty::F64, Ty::Int(t)) => {
                    let ft = self.ty(from);
                    let tr = self.intrinsic("llvm.trunc", &mut [ft]);
                    let xt = self.call(tr, &mut [x]);
                    // bounds are powers of two, exact in every float format
                    let (lo, hi) = if t.signed {
                        (-(2f64.powi(t.bits as i32 - 1)), 2f64.powi(t.bits as i32 - 1))
                    } else {
                        (0.0, 2f64.powi(t.bits as i32))
                    };
                    use LLVMRealPredicate::*;
                    let ge = self.fcmp(LLVMRealOGE, xt, LLVMConstReal(ft, lo));
                    let lt = self.fcmp(LLVMRealOLT, x, LLVMConstReal(ft, hi));
                    let ok = self.and(ge, lt);
                    self.guard(ok, Trap::Cast, line, col);
                    if t.signed { LLVMBuildFPToSI(self.b, x, tt, nm) } else { LLVMBuildFPToUI(self.b, x, tt, nm) }
                }
                _ => unreachable!("checker rejects cast {from} -> {to}"),
            }
        }
    }
}
