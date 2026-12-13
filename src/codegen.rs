//! Lowering of a checked, region-annotated Xir module to LLVM IR.
//!
//! - Safety policy: overflow, division, shift, cast and bounds checks are always
//!   emitted; LLVM removes the ones it proves unnecessary.
//! - Regions: frame and per-iteration regions are created and freed on every
//!   exit path; return-value allocations use the caller's region parameter.
//! - Async: functions that may suspend become LLVM switched-resume coroutines
//!   (stackless). They take the task handle first and return the coroutine handle.

use crate::ast::*;
use crate::check::{FnSig, Iface, Sigs};
use crate::llvm::cstr;
use crate::regions::{FnRegions, Place, Regions};
use crate::target::{Arch, Target};
use llvm_sys::core::*;
use llvm_sys::debuginfo::*;
use llvm_sys::prelude::*;
use llvm_sys::target::*;
use llvm_sys::{
    LLVMAttributeFunctionIndex, LLVMAttributeReturnIndex, LLVMIntPredicate, LLVMLinkage,
    LLVMModuleFlagBehavior, LLVMRealPredicate, LLVMUnnamedAddr,
};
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
    ResErr = 6,
}

pub const ENTRY_SYMBOL: &str = "xir_main";
pub const MAIN_KIND_SYMBOL: &str = "xir_main_kind";
pub const PROMISE_ALIGN: u32 = 16;

/// Symbol of a function in a replaceable module at a given generation.
pub fn module_symbol(module: &str, f: &str, generation: u32) -> String {
    format!("xir.m.{module}.{f}.{generation}")
}

/// Cross-module call slots used by the main module: (module, function) in slot order.
pub type SlotTable = Vec<(String, String)>;

pub struct Unit<'a> {
    /// "main", or the module name for a `use`d module.
    pub module: &'a str,
    pub generation: u32,
    pub src_name: &'a str,
    pub src_dir: &'a str,
    pub trap_path: &'a str,
    pub target: &'a Target,
    pub sigs: &'a Sigs,
    pub regions: &'a Regions,
    pub ifaces: &'a HashMap<String, Iface>,
}

type Fn = (LLVMValueRef, LLVMTypeRef);

struct Loop {
    id: LoopId,
    cond: LLVMBasicBlockRef,
    end: LLVMBasicBlockRef,
    /// Iteration region slot, if this loop allocates.
    region: Option<LLVMValueRef>,
}

/// Per-function state.
struct FnState {
    name: String,
    name_str: LLVMValueRef,
    is_async: bool,
    ret: Ty,
    task: LLVMValueRef,
    ret_region: LLVMValueRef,
    frame_region: Option<LLVMValueRef>,
    nursery: Option<LLVMValueRef>,
    /// Sync: return value slot. Async: the coroutine promise.
    ret_slot: Option<LLVMValueRef>,
    exit: LLVMBasicBlockRef,
    /// Block the entry block branches to (start, or coro.init).
    after_entry: LLVMBasicBlockRef,
    loops: Vec<Loop>,
    regions: FnRegions,
    // coroutine parts
    hdl: LLVMValueRef,
    cleanup: LLVMBasicBlockRef,
    suspend: LLVMBasicBlockRef,
}

pub struct Codegen<'a> {
    u: &'a Unit<'a>,
    ctx: LLVMContextRef,
    pub module: LLVMModuleRef,
    b: LLVMBuilderRef,
    alloca_b: LLVMBuilderRef,
    td: LLVMTargetDataRef,
    dib: LLVMDIBuilderRef,
    di_file: LLVMMetadataRef,
    scope: LLVMMetadataRef,
    funcs: HashMap<String, Fn>,
    rt: HashMap<&'static str, Fn>,
    strings: HashMap<Vec<u8>, LLVMValueRef>,
    file_str: LLVMValueRef,
    vars: HashMap<VarId, (LLVMValueRef, LLVMTypeRef)>,
    f: Option<FnState>,
    wrappers: HashMap<String, Fn>,
    pub slots: SlotTable,
}

/// Emit `m` into a new module owned by `ctx`. The caller runs verification and passes.
pub fn emit(
    u: &Unit,
    m: &Module,
    td: LLVMTargetDataRef,
    ctx: LLVMContextRef,
) -> (LLVMModuleRef, SlotTable) {
    unsafe {
        let module = LLVMModuleCreateWithNameInContext(cstr(u.src_name).as_ptr(), ctx);
        LLVMSetTarget(module, cstr(&u.target.triple).as_ptr());
        let dl = LLVMCopyStringRepOfTargetData(td);
        LLVMSetDataLayout(module, dl);
        LLVMDisposeMessage(dl);

        let dib = LLVMCreateDIBuilder(module);
        let di_file = LLVMDIBuilderCreateFile(
            dib,
            u.src_name.as_ptr().cast(),
            u.src_name.len(),
            u.src_dir.as_ptr().cast(),
            u.src_dir.len(),
        );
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
            LLVMAddModuleFlag(
                module,
                LLVMModuleFlagBehavior::LLVMModuleFlagBehaviorWarning,
                k.as_ptr().cast(),
                k.len(),
                md,
            );
        };
        flag("Debug Info Version", LLVMDebugMetadataVersion() as u64);
        flag("Dwarf Version", 5);

        let mut cg = Codegen {
            u,
            ctx,
            module,
            b: LLVMCreateBuilderInContext(ctx),
            alloca_b: LLVMCreateBuilderInContext(ctx),
            td,
            dib,
            di_file,
            scope: std::ptr::null_mut(),
            funcs: HashMap::new(),
            rt: HashMap::new(),
            strings: HashMap::new(),
            file_str: std::ptr::null_mut(),
            vars: HashMap::new(),
            f: None,
            wrappers: HashMap::new(),
            slots: Vec::new(),
        };
        cg.file_str = cg.string(u.trap_path.as_bytes());
        for f in &m.funcs {
            cg.declare(f);
        }
        for f in &m.funcs {
            if let Some(body) = &f.body {
                cg.define(f, body);
            }
        }
        if u.module == "main" {
            cg.emit_main_support(m);
        }
        LLVMDIBuilderFinalize(dib);
        LLVMDisposeDIBuilder(dib);
        LLVMDisposeBuilder(cg.b);
        LLVMDisposeBuilder(cg.alloca_b);
        (module, cg.slots)
    }
}

impl Codegen<'_> {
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
                Ty::Str | Ty::Buf(_) => self.view_ty(),
                Ty::Res(v) => {
                    let mut f = [self.ty(v), self.i32t()];
                    LLVMStructTypeInContext(self.ctx, f.as_mut_ptr(), 2, 0)
                }
                Ty::Task(_) => self.ptr(),
                Ty::Err => unreachable!("codegen on unchecked module"),
            }
        }
    }

    fn view_ty(&self) -> LLVMTypeRef {
        unsafe {
            let mut f = [self.ptr(), self.i64t()];
            LLVMStructTypeInContext(self.ctx, f.as_mut_ptr(), 2, 0)
        }
    }

    fn ptr(&self) -> LLVMTypeRef {
        unsafe { LLVMPointerTypeInContext(self.ctx, 0) }
    }
    fn i64t(&self) -> LLVMTypeRef {
        unsafe { LLVMInt64TypeInContext(self.ctx) }
    }
    fn i32t(&self) -> LLVMTypeRef {
        unsafe { LLVMInt32TypeInContext(self.ctx) }
    }
    fn i8t(&self) -> LLVMTypeRef {
        unsafe { LLVMInt8TypeInContext(self.ctx) }
    }
    fn i1t(&self) -> LLVMTypeRef {
        unsafe { LLVMInt1TypeInContext(self.ctx) }
    }
    fn void(&self) -> LLVMTypeRef {
        unsafe { LLVMVoidTypeInContext(self.ctx) }
    }
    fn c64(&self, v: u64) -> LLVMValueRef {
        unsafe { LLVMConstInt(self.i64t(), v, 0) }
    }
    fn c32(&self, v: u64) -> LLVMValueRef {
        unsafe { LLVMConstInt(self.i32t(), v, 0) }
    }
    fn null(&self) -> LLVMValueRef {
        unsafe { LLVMConstPointerNull(self.ptr()) }
    }
    fn size_of(&self, t: LLVMTypeRef) -> u64 {
        unsafe { LLVMABISizeOfType(self.td, t) }
    }
    fn align_of(&self, t: LLVMTypeRef) -> u32 {
        unsafe { LLVMABIAlignmentOfType(self.td, t) }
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
            let a = LLVMCreateStringAttribute(
                self.ctx,
                k.as_ptr().cast(),
                k.len() as u32,
                v.as_ptr().cast(),
                v.len() as u32,
            );
            LLVMAddAttributeAtIndex(f, LLVMAttributeFunctionIndex, a);
        }
    }

    fn target_attrs(&self, f: LLVMValueRef) {
        self.enum_attr(f, LLVMAttributeFunctionIndex, "nounwind");
        self.str_attr(f, "target-cpu", &self.u.target.cpu);
        if !self.u.target.features.is_empty() {
            self.str_attr(f, "target-features", &self.u.target.features);
        }
    }

    fn ext_attr(&self, f: LLVMValueRef, idx: c_uint, t: &Ty) {
        match t {
            Ty::Int(i) if i.bits < 32 => {
                self.enum_attr(f, idx, if i.signed { "signext" } else { "zeroext" })
            }
            Ty::Bool => self.enum_attr(f, idx, "zeroext"),
            _ => {}
        }
    }

    /// Private constant byte string; returns its address.
    fn string(&mut self, s: &[u8]) -> LLVMValueRef {
        if let Some(g) = self.strings.get(s) {
            return *g;
        }
        unsafe {
            let c = LLVMConstStringInContext(self.ctx, s.as_ptr().cast(), s.len() as u32, 0);
            let g = LLVMAddGlobal(self.module, LLVMTypeOf(c), c"xir.str".as_ptr());
            LLVMSetInitializer(g, c);
            LLVMSetGlobalConstant(g, 1);
            LLVMSetLinkage(g, LLVMLinkage::LLVMPrivateLinkage);
            LLVMSetUnnamedAddress(g, LLVMUnnamedAddr::LLVMGlobalUnnamedAddr);
            self.strings.insert(s.to_vec(), g);
            g
        }
    }

    /// Runtime entry point, declared on first use.
    fn rt(&mut self, name: &'static str) -> Fn {
        if let Some(f) = self.rt.get(name) {
            return *f;
        }
        let (p, i64t, i32t, v) = (self.ptr(), self.i64t(), self.i32t(), self.void());
        let (ret, mut params): (LLVMTypeRef, Vec<LLVMTypeRef>) = match name {
            "xir_rt_trap" => (v, vec![i32t, p, i32t, i32t, p]),
            "xir_rt_region_new" => (p, vec![p]),
            "xir_rt_region_free" => (v, vec![p]),
            "xir_rt_alloc" => (p, vec![p, i64t, i64t]),
            "xir_rt_frame_alloc" => (p, vec![i64t]),
            "xir_rt_frame_free" => (v, vec![p]),
            "xir_rt_print" => (v, vec![i32t, i64t, p, i64t]),
            "xir_rt_now_ns" => (i64t, vec![]),
            "xir_rt_call_begin" => (v, vec![p, p]),
            "xir_rt_call_end" => (v, vec![p]),
            "xir_rt_push" => (v, vec![p, p]),
            "xir_rt_sleep" => (v, vec![p, i64t]),
            "xir_rt_yield" => (v, vec![p]),
            "xir_rt_read_file" => (i64t, vec![p, p, i64t]),
            "xir_rt_write_file" => (i64t, vec![p, p, i64t, p, i64t]),
            "xir_rt_op_buf" => (i32t, vec![p, i64t, p, p, p]),
            "xir_rt_op_i64" => (i32t, vec![p, i64t, p]),
            "xir_rt_task_new" => (p, vec![p, p, p]),
            "xir_rt_task_start" => (v, vec![p, p, p]),
            "xir_rt_task_done" => (i32t, vec![p]),
            "xir_rt_wait_task" => (v, vec![p, p]),
            "xir_rt_task_root" => (p, vec![p]),
            "xir_rt_nursery_done" => (i32t, vec![p, p]),
            "xir_rt_nursery_block" => (v, vec![p, p]),
            "xir_rt_nursery_free" => (v, vec![p]),
            "xir_rt_slot" => (p, vec![i32t]),
            _ => unreachable!("runtime fn {name}"),
        };
        unsafe {
            let fty = LLVMFunctionType(ret, params.as_mut_ptr(), params.len() as u32, 0);
            let f = LLVMAddFunction(self.module, cstr(name).as_ptr(), fty);
            self.enum_attr(f, LLVMAttributeFunctionIndex, "nounwind");
            if name == "xir_rt_trap" {
                self.enum_attr(f, LLVMAttributeFunctionIndex, "noreturn");
                self.enum_attr(f, LLVMAttributeFunctionIndex, "cold");
            }
            self.rt.insert(name, (f, fty));
            (f, fty)
        }
    }

    fn call_rt(&mut self, name: &'static str, args: &mut [LLVMValueRef]) -> LLVMValueRef {
        let f = self.rt(name);
        self.call(f, args)
    }

    fn call(&self, f: Fn, args: &mut [LLVMValueRef]) -> LLVMValueRef {
        unsafe {
            LLVMBuildCall2(
                self.b,
                f.1,
                f.0,
                args.as_mut_ptr(),
                args.len() as u32,
                c"".as_ptr(),
            )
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

    fn token_none(&self) -> LLVMValueRef {
        unsafe { LLVMConstNull(LLVMTokenTypeInContext(self.ctx)) }
    }

    // ---------- signatures ----------

    fn symbol(&self, name: &str, is_main_fn: bool) -> String {
        if self.u.module == "main" {
            if is_main_fn {
                ENTRY_SYMBOL.to_string()
            } else {
                name.to_string()
            }
        } else {
            module_symbol(self.u.module, name, self.u.generation)
        }
    }

    /// LLVM type of a Xir function: [task] [ret region] params -> (handle | ret).
    fn fn_type(&self, sig: &FnSig) -> LLVMTypeRef {
        unsafe {
            let mut params = Vec::new();
            if sig.is_async {
                params.push(self.ptr());
            }
            if sig.ret.carries_region() {
                params.push(self.ptr());
            }
            params.extend(sig.params.iter().map(|p| self.ty(p)));
            let ret = if sig.is_async {
                self.ptr()
            } else {
                self.ty(&sig.ret)
            };
            LLVMFunctionType(ret, params.as_mut_ptr(), params.len() as u32, 0)
        }
    }

    fn declare(&mut self, f: &Func) {
        let sig = self.u.sigs[&f.name].clone();
        unsafe {
            if f.body.is_none() {
                let mut params: Vec<LLVMTypeRef> =
                    f.params.iter().map(|p| self.ty(&p.ty)).collect();
                let fty =
                    LLVMFunctionType(self.ty(&f.ret), params.as_mut_ptr(), params.len() as u32, 0);
                let fv = LLVMAddFunction(self.module, cstr(&f.name).as_ptr(), fty);
                for (i, p) in f.params.iter().enumerate() {
                    self.ext_attr(fv, i as c_uint + 1, &p.ty);
                }
                self.ext_attr(fv, LLVMAttributeReturnIndex, &f.ret);
                self.funcs.insert(f.name.clone(), (fv, fty));
                return;
            }
            let fty = self.fn_type(&sig);
            let sym = self.symbol(&f.name, f.name == "main");
            let fv = LLVMAddFunction(self.module, cstr(&sym).as_ptr(), fty);
            if self.u.module == "main" && f.name != "main" {
                LLVMSetLinkage(fv, LLVMLinkage::LLVMInternalLinkage);
            }
            self.target_attrs(fv);
            if sig.is_async {
                self.enum_attr(fv, LLVMAttributeFunctionIndex, "presplitcoroutine");
            }
            self.funcs.insert(f.name.clone(), (fv, fty));
        }
    }

    // ---------- debug info ----------

    fn subprogram(&mut self, fv: LLVMValueRef, name: &str, linkage: &str, line: u32, local: bool) {
        unsafe {
            let mut none: [LLVMMetadataRef; 0] = [];
            let sub_ty = LLVMDIBuilderCreateSubroutineType(
                self.dib,
                self.di_file,
                none.as_mut_ptr(),
                0,
                LLVMDIFlagZero,
            );
            let sp = LLVMDIBuilderCreateFunction(
                self.dib,
                self.di_file,
                name.as_ptr().cast(),
                name.len(),
                linkage.as_ptr().cast(),
                linkage.len(),
                self.di_file,
                line,
                sub_ty,
                local as i32,
                1,
                line,
                LLVMDIFlagZero,
                1,
            );
            LLVMSetSubprogram(fv, sp);
            self.scope = sp;
        }
    }

    fn di_type(&self, t: &Ty) -> Option<LLVMMetadataRef> {
        unsafe {
            let basic = |name: &str, bits: u64, enc: u32| {
                LLVMDIBuilderCreateBasicType(
                    self.dib,
                    name.as_ptr().cast(),
                    name.len(),
                    bits,
                    enc,
                    LLVMDIFlagZero,
                )
            };
            match t {
                Ty::Int(i) => Some(basic(
                    &t.to_string(),
                    i.bits as u64,
                    if i.signed { 5 } else { 8 },
                )),
                Ty::F32 => Some(basic("f32", 32, 4)),
                Ty::F64 => Some(basic("f64", 64, 4)),
                Ty::Bool => Some(basic("bool", 8, 2)),
                Ty::Array(e, n) => {
                    let et = self.di_type(e)?;
                    let lt = self.ty(t);
                    let mut sub = [LLVMDIBuilderGetOrCreateSubrange(self.dib, 0, *n as i64)];
                    Some(LLVMDIBuilderCreateArrayType(
                        self.dib,
                        self.size_of(lt) * 8,
                        self.align_of(lt) * 8,
                        et,
                        sub.as_mut_ptr(),
                        1,
                    ))
                }
                _ => None,
            }
        }
    }

    fn declare_var(&mut self, slot: LLVMValueRef, name: &str, t: &Ty, line: u32, col: u32) {
        let Some(dt) = self.di_type(t) else { return };
        unsafe {
            let v = LLVMDIBuilderCreateAutoVariable(
                self.dib,
                self.scope,
                name.as_ptr().cast(),
                name.len(),
                self.di_file,
                line,
                dt,
                1,
                LLVMDIFlagZero,
                0,
            );
            let expr = LLVMDIBuilderCreateExpression(self.dib, std::ptr::null_mut(), 0);
            let loc = LLVMDIBuilderCreateDebugLocation(
                self.ctx,
                line,
                col,
                self.scope,
                std::ptr::null_mut(),
            );
            LLVMDIBuilderInsertDeclareAtEnd(
                self.dib,
                slot,
                v,
                expr,
                loc,
                LLVMGetInsertBlock(self.b),
            );
        }
    }

    fn set_loc(&self, line: u32, col: u32) {
        unsafe {
            let loc = LLVMDIBuilderCreateDebugLocation(
                self.ctx,
                line,
                col,
                self.scope,
                std::ptr::null_mut(),
            );
            LLVMSetCurrentDebugLocation2(self.b, loc);
        }
    }

    // ---------- blocks ----------

    fn fs(&self) -> &FnState {
        self.f.as_ref().unwrap()
    }
    fn fs_mut(&mut self) -> &mut FnState {
        self.f.as_mut().unwrap()
    }
    fn cur_fn(&self) -> LLVMValueRef {
        unsafe { LLVMGetBasicBlockParent(LLVMGetInsertBlock(self.b)) }
    }
    fn alloca_ll(&self, t: LLVMTypeRef, name: &str) -> LLVMValueRef {
        unsafe { LLVMBuildAlloca(self.alloca_b, t, cstr(name).as_ptr()) }
    }
    fn alloca(&self, t: &Ty, name: &str) -> LLVMValueRef {
        self.alloca_ll(self.ty(t), name)
    }
    fn terminated(&self) -> bool {
        unsafe { !LLVMGetBasicBlockTerminator(LLVMGetInsertBlock(self.b)).is_null() }
    }
    fn new_block(&self, name: &str) -> LLVMBasicBlockRef {
        unsafe { LLVMAppendBasicBlockInContext(self.ctx, self.cur_fn(), cstr(name).as_ptr()) }
    }
    fn at(&self, bb: LLVMBasicBlockRef) {
        unsafe { LLVMPositionBuilderAtEnd(self.b, bb) }
    }
    fn br(&self, bb: LLVMBasicBlockRef) {
        if !self.terminated() {
            unsafe { LLVMBuildBr(self.b, bb) };
        }
    }
    fn load(&self, t: LLVMTypeRef, p: LLVMValueRef) -> LLVMValueRef {
        unsafe { LLVMBuildLoad2(self.b, t, p, c"".as_ptr()) }
    }
    fn store(&self, v: LLVMValueRef, p: LLVMValueRef) {
        unsafe { LLVMBuildStore(self.b, v, p) };
    }
    fn extract(&self, v: LLVMValueRef, i: u32) -> LLVMValueRef {
        unsafe { LLVMBuildExtractValue(self.b, v, i, c"".as_ptr()) }
    }
    fn insert(&self, agg: LLVMValueRef, v: LLVMValueRef, i: u32) -> LLVMValueRef {
        unsafe { LLVMBuildInsertValue(self.b, agg, v, i, c"".as_ptr()) }
    }
    fn undef(&self, t: LLVMTypeRef) -> LLVMValueRef {
        unsafe { LLVMGetUndef(t) }
    }
    fn view(&self, p: LLVMValueRef, n: LLVMValueRef) -> LLVMValueRef {
        let v = self.insert(self.undef(self.view_ty()), p, 0);
        self.insert(v, n, 1)
    }

    // ---------- function bodies ----------

    fn define(&mut self, f: &Func, body: &Block) {
        let sig = self.u.sigs[&f.name].clone();
        let regions = self.u.regions.get(&f.name).cloned().unwrap_or_default();
        let (fv, _) = self.funcs[&f.name];
        self.vars.clear();
        let sym = self.symbol(&f.name, f.name == "main");
        self.subprogram(
            fv,
            &f.name,
            &sym,
            f.span.line,
            self.u.module == "main" && f.name != "main",
        );
        let name_str = self.string(format!("{}\0", f.name).as_bytes());
        unsafe {
            let entry = LLVMAppendBasicBlockInContext(self.ctx, fv, c"entry".as_ptr());
            LLVMPositionBuilderAtEnd(self.alloca_b, entry);
            let start = LLVMAppendBasicBlockInContext(self.ctx, fv, c"start".as_ptr());
            let mut st = FnState {
                name: f.name.clone(),
                name_str,
                is_async: sig.is_async,
                ret: f.ret.clone(),
                task: std::ptr::null_mut(),
                ret_region: std::ptr::null_mut(),
                frame_region: None,
                nursery: None,
                ret_slot: None,
                exit: std::ptr::null_mut(),
                after_entry: start,
                loops: Vec::new(),
                regions: regions.clone(),
                hdl: std::ptr::null_mut(),
                cleanup: std::ptr::null_mut(),
                suspend: std::ptr::null_mut(),
            };
            let mut pi = 0;
            if sig.is_async {
                st.task = LLVMGetParam(fv, pi);
                pi += 1;
            }
            if sig.ret.carries_region() {
                st.ret_region = LLVMGetParam(fv, pi);
                pi += 1;
            }
            self.f = Some(st);
            self.set_loc(f.span.line, f.span.col);
            if sig.is_async {
                self.begin_coroutine(fv, &f.ret, entry, start);
            } else {
                if f.ret != Ty::Unit {
                    let slot = self.alloca(&f.ret, "ret");
                    self.fs_mut().ret_slot = Some(slot);
                }
            }
            self.at(start);
            self.set_loc(f.span.line, f.span.col);
            for (i, p) in f.params.iter().enumerate() {
                let slot = self.alloca(&p.ty, &p.name);
                self.store(LLVMGetParam(fv, pi + i as u32), slot);
                self.declare_var(slot, &p.name, &p.ty, p.span.line, p.span.col);
                self.vars.insert(p.id, (slot, self.ty(&p.ty)));
            }
            if regions.frame {
                let slot = self.alloca_ll(self.ptr(), "frame.region");
                let label = self
                    .string(format!("{}@{}:{}\0", f.name, self.u.src_name, f.span.line).as_bytes());
                let r = self.call_rt("xir_rt_region_new", &mut [label]);
                self.store(r, slot);
                self.fs_mut().frame_region = Some(slot);
            }
            if contains_spawn(body) {
                let slot = self.alloca_ll(self.ptr(), "nursery");
                self.store(self.null(), slot);
                self.fs_mut().nursery = Some(slot);
            }
            let exit = LLVMAppendBasicBlockInContext(self.ctx, fv, c"exit".as_ptr());
            self.fs_mut().exit = exit;
            self.block(body);
            self.br(exit);
            LLVMMoveBasicBlockAfter(exit, LLVMGetLastBasicBlock(fv));
            self.at(exit);
            self.emit_exit();
            self.close_entry(entry);
        }
        self.f = None;
    }

    /// The entry block holds only allocas; it is terminated once the function is complete.
    fn close_entry(&self, entry: LLVMBasicBlockRef) {
        unsafe {
            LLVMPositionBuilderAtEnd(self.alloca_b, entry);
            LLVMBuildBr(self.alloca_b, self.fs().after_entry);
        }
    }

    /// Coroutine prologue in `entry`: id, allocation through the runtime, begin.
    fn begin_coroutine(
        &mut self,
        fv: LLVMValueRef,
        ret: &Ty,
        entry: LLVMBasicBlockRef,
        start: LLVMBasicBlockRef,
    ) {
        unsafe {
            let pty = if *ret == Ty::Unit {
                self.i8t()
            } else {
                self.ty(ret)
            };
            let promise = self.alloca_ll(pty, "promise");
            LLVMSetAlignment(promise, PROMISE_ALIGN);
            self.fs_mut().ret_slot = Some(promise);
            let init = LLVMAppendBasicBlockInContext(self.ctx, fv, c"coro.init".as_ptr());
            self.fs_mut().after_entry = init;
            let _ = entry;
            self.at(init);
            let id_f = self.intrinsic("llvm.coro.id", &mut []);
            let id = self.call(id_f, &mut [self.c32(0), promise, self.null(), self.null()]);
            let alloc_f = self.intrinsic("llvm.coro.alloc", &mut []);
            let need = self.call(alloc_f, &mut [id]);
            let dyn_bb = LLVMAppendBasicBlockInContext(self.ctx, fv, c"coro.alloc".as_ptr());
            let begin_bb = LLVMAppendBasicBlockInContext(self.ctx, fv, c"coro.begin".as_ptr());
            LLVMBuildCondBr(self.b, need, dyn_bb, begin_bb);
            self.at(dyn_bb);
            let size_f = self.intrinsic("llvm.coro.size", &mut [self.i64t()]);
            let size = self.call(size_f, &mut []);
            let mem = self.call_rt("xir_rt_frame_alloc", &mut [size]);
            LLVMBuildBr(self.b, begin_bb);
            self.at(begin_bb);
            let phi = LLVMBuildPhi(self.b, self.ptr(), c"".as_ptr());
            let mut vals = [self.null(), mem];
            let mut bbs = [init, dyn_bb];
            LLVMAddIncoming(phi, vals.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            let begin_f = self.intrinsic("llvm.coro.begin", &mut []);
            let hdl = self.call(begin_f, &mut [id, phi]);
            LLVMBuildBr(self.b, start);

            let cleanup = LLVMAppendBasicBlockInContext(self.ctx, fv, c"coro.cleanup".as_ptr());
            let suspend = LLVMAppendBasicBlockInContext(self.ctx, fv, c"coro.suspend".as_ptr());
            self.at(cleanup);
            let free_f = self.intrinsic("llvm.coro.free", &mut []);
            let m = self.call(free_f, &mut [id, hdl]);
            self.call_rt("xir_rt_frame_free", &mut [m]);
            LLVMBuildBr(self.b, suspend);
            self.at(suspend);
            let end_f = self.intrinsic("llvm.coro.end", &mut []);
            self.call(
                end_f,
                &mut [hdl, LLVMConstInt(self.i1t(), 0, 0), self.token_none()],
            );
            LLVMBuildRet(self.b, hdl);
            let st = self.fs_mut();
            st.hdl = hdl;
            st.cleanup = cleanup;
            st.suspend = suspend;
        }
    }

    /// Suspend the coroutine; continue in a fresh block when resumed.
    fn suspend(&mut self, final_: bool) {
        unsafe {
            let f = self.intrinsic("llvm.coro.suspend", &mut []);
            let s = self.call(
                f,
                &mut [
                    self.token_none(),
                    LLVMConstInt(self.i1t(), final_ as u64, 0),
                ],
            );
            let (cleanup, suspend) = (self.fs().cleanup, self.fs().suspend);
            let sw = LLVMBuildSwitch(self.b, s, suspend, 2);
            LLVMAddCase(sw, LLVMConstInt(self.i8t(), 1, 0), cleanup);
            if !final_ {
                let resume = self.new_block("resume");
                LLVMAddCase(sw, LLVMConstInt(self.i8t(), 0, 0), resume);
                self.at(resume);
            }
        }
    }

    /// `while !cond() { block(); suspend }` around runtime polling calls.
    fn wait_until(
        &mut self,
        mut check: impl FnMut(&mut Self) -> LLVMValueRef,
        mut block: impl FnMut(&mut Self),
    ) {
        unsafe {
            let head = self.new_block("wait.check");
            let park = self.new_block("wait.park");
            let done = self.new_block("wait.done");
            self.br(head);
            self.at(head);
            let d = check(self);
            let is = LLVMBuildICmp(
                self.b,
                LLVMIntPredicate::LLVMIntNE,
                d,
                self.c32(0),
                c"".as_ptr(),
            );
            LLVMBuildCondBr(self.b, is, done, park);
            self.at(park);
            block(self);
            self.suspend(false);
            LLVMBuildBr(self.b, head);
            self.at(done);
        }
    }

    /// Function exit: join child tasks, free the frame region, return or final-suspend.
    fn emit_exit(&mut self) {
        unsafe {
            if let Some(slot) = self.fs().nursery {
                let task = self.fs().task;
                self.wait_until(
                    |cg| cg.call_rt("xir_rt_nursery_done", &mut [task, slot]),
                    |cg| {
                        cg.call_rt("xir_rt_nursery_block", &mut [task, slot]);
                    },
                );
                self.call_rt("xir_rt_nursery_free", &mut [slot]);
            }
            if let Some(slot) = self.fs().frame_region {
                let r = self.load(self.ptr(), slot);
                self.call_rt("xir_rt_region_free", &mut [r]);
            }
            if self.fs().is_async {
                self.suspend(true);
            } else if let Some(slot) = self.fs().ret_slot {
                let t = self.ty(&self.fs().ret.clone());
                let v = self.load(t, slot);
                LLVMBuildRet(self.b, v);
            } else {
                LLVMBuildRetVoid(self.b);
            }
        }
    }

    fn free_loop_regions(&mut self, all: bool) {
        let slots: Vec<LLVMValueRef> = if all {
            self.fs()
                .loops
                .iter()
                .rev()
                .filter_map(|l| l.region)
                .collect()
        } else {
            self.fs()
                .loops
                .last()
                .and_then(|l| l.region)
                .into_iter()
                .collect()
        };
        for slot in slots {
            let r = self.load(self.ptr(), slot);
            self.call_rt("xir_rt_region_free", &mut [r]);
        }
    }

    /// Store the return value and leave through the exit block.
    fn emit_ret(&mut self, v: Option<LLVMValueRef>) {
        if let (Some(v), Some(slot)) = (v, self.fs().ret_slot) {
            self.store(v, slot);
        }
        self.free_loop_regions(true);
        let exit = self.fs().exit;
        self.br(exit);
    }

    fn block(&mut self, b: &Block) {
        for s in &b.stmts {
            if self.terminated() {
                let dead = self.new_block("dead");
                self.at(dead);
            }
            self.set_loc(s.span.line, s.span.col);
            self.stmt(s);
        }
    }

    fn stmt(&mut self, s: &Stmt) {
        unsafe {
            match &s.kind {
                StmtKind::Let { name, id, init, .. } => {
                    let t = init.ty.clone();
                    let slot = self.alloca(&t, name);
                    if matches!(t, Ty::Array(..)) {
                        self.store_array(init, slot);
                    } else {
                        let v = self.expr(init);
                        self.store(v, slot);
                    }
                    self.declare_var(slot, name, &t, s.span.line, s.span.col);
                    self.vars.insert(*id, (slot, self.ty(&t)));
                }
                StmtKind::Assign { target, value } => {
                    if let Ty::Array(..) = &target.ty {
                        let tmp = self.alloca(&target.ty, "tmp");
                        self.store_array(value, tmp);
                        let (dst, lt) = self.place(target);
                        self.copy_mem(dst, tmp, lt);
                    } else {
                        let v = self.expr(value);
                        let (dst, _) = self.place(target);
                        self.store(v, dst);
                    }
                }
                StmtKind::If { cond, then, els } => {
                    let c = self.expr(cond);
                    let then_bb = self.new_block("then");
                    let end_bb = self.new_block("endif");
                    let else_bb = if els.is_some() {
                        self.new_block("else")
                    } else {
                        end_bb
                    };
                    LLVMBuildCondBr(self.b, c, then_bb, else_bb);
                    self.at(then_bb);
                    self.block(then);
                    self.br(end_bb);
                    if let Some(e) = els {
                        self.at(else_bb);
                        self.block(e);
                        self.br(end_bb);
                    }
                    LLVMMoveBasicBlockAfter(end_bb, LLVMGetLastBasicBlock(self.cur_fn()));
                    self.at(end_bb);
                }
                StmtKind::While { id, cond, body } => {
                    let cond_bb = self.new_block("while.cond");
                    let body_bb = self.new_block("while.body");
                    let end_bb = self.new_block("while.end");
                    self.br(cond_bb);
                    self.at(cond_bb);
                    let c = self.expr(cond);
                    LLVMBuildCondBr(self.b, c, body_bb, end_bb);
                    self.at(body_bb);
                    let region = if self.fs().regions.loops.contains(id) {
                        let slot = self.alloca_ll(self.ptr(), "iter.region");
                        let label = self.string(
                            format!(
                                "{}@{}:{} loop\0",
                                self.fs().name,
                                self.u.src_name,
                                s.span.line
                            )
                            .as_bytes(),
                        );
                        let r = self.call_rt("xir_rt_region_new", &mut [label]);
                        self.store(r, slot);
                        Some(slot)
                    } else {
                        None
                    };
                    self.fs_mut().loops.push(Loop {
                        id: *id,
                        cond: cond_bb,
                        end: end_bb,
                        region,
                    });
                    self.block(body);
                    if !self.terminated() {
                        self.free_loop_regions(false);
                        self.br(cond_bb);
                    }
                    self.fs_mut().loops.pop();
                    LLVMMoveBasicBlockAfter(end_bb, LLVMGetLastBasicBlock(self.cur_fn()));
                    self.at(end_bb);
                }
                StmtKind::Break => {
                    self.free_loop_regions(false);
                    let end = self.fs().loops.last().unwrap().end;
                    self.br(end);
                }
                StmtKind::Continue => {
                    self.free_loop_regions(false);
                    let cond = self.fs().loops.last().unwrap().cond;
                    self.br(cond);
                }
                StmtKind::Ret(v) => {
                    let val = v.as_ref().map(|e| self.expr(e));
                    self.emit_ret(val);
                }
                StmtKind::Expr(e) => {
                    self.expr(e);
                }
                StmtKind::Block(b) => self.block(b),
            }
        }
    }

    // ---------- checks ----------

    /// Continue only if `ok` is true; otherwise call the runtime trap (noreturn).
    fn guard(&mut self, ok: LLVMValueRef, kind: Trap, line: u32, col: u32) {
        unsafe {
            if !LLVMIsAConstantInt(ok).is_null() && LLVMConstIntGetZExtValue(ok) == 1 {
                return;
            }
            let trap_bb = self.new_block("trap");
            let cont_bb = self.new_block("cont");
            LLVMBuildCondBr(self.b, ok, cont_bb, trap_bb);
            self.at(trap_bb);
            self.set_loc(line, col);
            let name = self.fs().name_str;
            let file = self.file_str;
            self.call_rt(
                "xir_rt_trap",
                &mut [
                    self.c32(kind as u64),
                    file,
                    self.c32(line as u64),
                    self.c32(col as u64),
                    name,
                ],
            );
            LLVMBuildUnreachable(self.b);
            self.at(cont_bb);
        }
    }

    fn checked_arith(
        &mut self,
        op: &str,
        it: IntTy,
        l: LLVMValueRef,
        r: LLVMValueRef,
        e: &Expr,
    ) -> LLVMValueRef {
        unsafe {
            let name = format!(
                "llvm.{}{}.with.overflow",
                if it.signed { "s" } else { "u" },
                op
            );
            let f = self.intrinsic(&name, &mut [LLVMTypeOf(l)]);
            let res = self.call(f, &mut [l, r]);
            let v = self.extract(res, 0);
            let of = self.extract(res, 1);
            let ok = LLVMBuildNot(self.b, of, c"".as_ptr());
            self.guard(ok, Trap::Overflow, e.span.line, e.span.col);
            v
        }
    }

    fn icmp(&self, p: LLVMIntPredicate, a: LLVMValueRef, b: LLVMValueRef) -> LLVMValueRef {
        unsafe { LLVMBuildICmp(self.b, p, a, b, c"".as_ptr()) }
    }
    fn fcmp(&self, p: LLVMRealPredicate, a: LLVMValueRef, b: LLVMValueRef) -> LLVMValueRef {
        unsafe { LLVMBuildFCmp(self.b, p, a, b, c"".as_ptr()) }
    }
    fn and(&self, a: LLVMValueRef, b: LLVMValueRef) -> LLVMValueRef {
        unsafe { LLVMBuildAnd(self.b, a, b, c"".as_ptr()) }
    }
    fn const_int(&self, t: LLVMTypeRef, bits: u32, v: i128) -> LLVMValueRef {
        let mask: u128 = if bits >= 128 {
            u128::MAX
        } else {
            (1u128 << bits) - 1
        };
        unsafe { LLVMConstInt(t, ((v as u128) & mask) as u64, 0) }
    }
    /// Widen an integer index or length to i64 by its signedness.
    fn to_i64(&self, v: LLVMValueRef, t: &Ty) -> LLVMValueRef {
        let Ty::Int(it) = t else { unreachable!() };
        unsafe {
            if it.bits == 64 {
                v
            } else if it.signed {
                LLVMBuildSExt(self.b, v, self.i64t(), c"".as_ptr())
            } else {
                LLVMBuildZExt(self.b, v, self.i64t(), c"".as_ptr())
            }
        }
    }

    // ---------- places ----------

    fn place(&mut self, e: &Expr) -> (LLVMValueRef, LLVMTypeRef) {
        unsafe {
            match &e.kind {
                ExprKind::Var(_, id) => self.vars[id],
                ExprKind::Index(base, idx) => {
                    let et = self.ty(&e.ty);
                    match &base.ty {
                        Ty::Array(_, n) => {
                            let (bp, bt) = self.place(base);
                            let iv = self.expr(idx);
                            let i = self.to_i64(iv, &idx.ty);
                            let ok = self.icmp(LLVMIntPredicate::LLVMIntULT, i, self.c64(*n));
                            self.guard(ok, Trap::Bounds, e.span.line, e.span.col);
                            let mut ix = [self.c64(0), i];
                            (
                                LLVMBuildInBoundsGEP2(
                                    self.b,
                                    bt,
                                    bp,
                                    ix.as_mut_ptr(),
                                    2,
                                    c"".as_ptr(),
                                ),
                                et,
                            )
                        }
                        _ => {
                            let v = self.expr(base);
                            let iv = self.expr(idx);
                            let i = self.to_i64(iv, &idx.ty);
                            let (p, n) = (self.extract(v, 0), self.extract(v, 1));
                            let ok = self.icmp(LLVMIntPredicate::LLVMIntULT, i, n);
                            self.guard(ok, Trap::Bounds, e.span.line, e.span.col);
                            let mut ix = [i];
                            (
                                LLVMBuildInBoundsGEP2(
                                    self.b,
                                    et,
                                    p,
                                    ix.as_mut_ptr(),
                                    1,
                                    c"".as_ptr(),
                                ),
                                et,
                            )
                        }
                    }
                }
                _ => unreachable!("checker guarantees place expressions"),
            }
        }
    }

    fn copy_mem(&self, dst: LLVMValueRef, src: LLVMValueRef, t: LLVMTypeRef) {
        unsafe {
            let size = self.c64(self.size_of(t));
            let align = self.align_of(t);
            LLVMBuildMemMove(self.b, dst, align, src, align, size);
        }
    }

    /// Store `count` copies of `val` (or of the array at `tmp`) at `dst`.
    fn fill(
        &mut self,
        dst: LLVMValueRef,
        et: LLVMTypeRef,
        count: LLVMValueRef,
        val: Option<LLVMValueRef>,
        tmp: Option<LLVMValueRef>,
    ) {
        unsafe {
            if let Some(v) = val
                && LLVMIsNull(v) != 0
            {
                let size = LLVMBuildMul(self.b, count, self.c64(self.size_of(et)), c"".as_ptr());
                LLVMBuildMemSet(
                    self.b,
                    dst,
                    LLVMConstInt(self.i8t(), 0, 0),
                    size,
                    self.align_of(et),
                );
                return;
            }
            let pre = LLVMGetInsertBlock(self.b);
            let body = self.new_block("fill.body");
            let end = self.new_block("fill.end");
            let any = self.icmp(LLVMIntPredicate::LLVMIntNE, count, self.c64(0));
            LLVMBuildCondBr(self.b, any, body, end);
            self.at(body);
            let i = LLVMBuildPhi(self.b, self.i64t(), c"i".as_ptr());
            let mut ix = [i];
            let p = LLVMBuildInBoundsGEP2(self.b, et, dst, ix.as_mut_ptr(), 1, c"".as_ptr());
            match (val, tmp) {
                (Some(v), _) => self.store(v, p),
                (None, Some(t)) => self.copy_mem(p, t, et),
                _ => unreachable!(),
            }
            let next = LLVMBuildNUWAdd(self.b, i, self.c64(1), c"".as_ptr());
            let more = self.icmp(LLVMIntPredicate::LLVMIntULT, next, count);
            LLVMBuildCondBr(self.b, more, body, end);
            let mut vals = [self.c64(0), next];
            let mut bbs = [pre, body];
            LLVMAddIncoming(i, vals.as_mut_ptr(), bbs.as_mut_ptr(), 2);
            self.at(end);
        }
    }

    /// Write an array-typed expression into memory at `dst`.
    fn store_array(&mut self, e: &Expr, dst: LLVMValueRef) {
        unsafe {
            let at = self.ty(&e.ty);
            let Ty::Array(elem, n) = &e.ty else {
                unreachable!()
            };
            let et = self.ty(elem);
            match &e.kind {
                ExprKind::ArrayLit(elems) => {
                    for (i, el) in elems.iter().enumerate() {
                        let mut ix = [self.c64(0), self.c64(i as u64)];
                        let p = LLVMBuildInBoundsGEP2(
                            self.b,
                            at,
                            dst,
                            ix.as_mut_ptr(),
                            2,
                            c"".as_ptr(),
                        );
                        if matches!(el.ty, Ty::Array(..)) {
                            self.store_array(el, p);
                        } else {
                            let v = self.expr(el);
                            self.store(v, p);
                        }
                    }
                }
                ExprKind::ArrayRepeat(v, _) => {
                    if matches!(v.ty, Ty::Array(..)) {
                        let tmp = self.alloca(&v.ty, "rep");
                        self.store_array(v, tmp);
                        self.fill(dst, et, self.c64(*n), None, Some(tmp));
                    } else {
                        let val = self.expr(v);
                        self.fill(dst, et, self.c64(*n), Some(val), None);
                    }
                }
                ExprKind::Var(..) | ExprKind::Index(..) => {
                    let (src, _) = self.place(e);
                    self.copy_mem(dst, src, at);
                }
                _ => unreachable!("checker limits array expressions"),
            }
        }
    }

    // ---------- regions ----------

    fn region_for(&self, site: SiteId) -> LLVMValueRef {
        let st = self.fs();
        match st.regions.alloc.get(&site) {
            Some(Place::Frame) => self.load(self.ptr(), st.frame_region.expect("frame region")),
            Some(Place::Loop(l)) => {
                let slot = st
                    .loops
                    .iter()
                    .find(|x| x.id == *l)
                    .and_then(|x| x.region)
                    .expect("loop region");
                self.load(self.ptr(), slot)
            }
            Some(Place::Ret) => st.ret_region,
            None => panic!("no region placement for site {site} in {}", st.name),
        }
    }

    // ---------- calls and async ----------

    fn site_label(&mut self, e: &Expr) -> LLVMValueRef {
        let s = format!(
            "{}@{}:{}:{}\0",
            self.fs().name,
            self.u.trap_path,
            e.span.line,
            e.span.col
        );
        self.string(s.as_bytes())
    }

    /// Await a coroutine handle created by an async call, then read its result.
    fn await_handle(&mut self, h: LLVMValueRef, ret: &Ty) -> LLVMValueRef {
        unsafe {
            let task = self.fs().task;
            let done_f = self.intrinsic("llvm.coro.done", &mut []);
            self.wait_until(
                |cg| {
                    let d = cg.call(done_f, &mut [h]);
                    LLVMBuildZExt(cg.b, d, cg.i32t(), c"".as_ptr())
                },
                |cg| {
                    cg.call_rt("xir_rt_push", &mut [task, h]);
                },
            );
            let v = self.read_promise(h, ret);
            let destroy = self.intrinsic("llvm.coro.destroy", &mut []);
            self.call(destroy, &mut [h]);
            v
        }
    }

    fn read_promise(&mut self, h: LLVMValueRef, ret: &Ty) -> LLVMValueRef {
        unsafe {
            if *ret == Ty::Unit {
                return std::ptr::null_mut();
            }
            let pf = self.intrinsic("llvm.coro.promise", &mut []);
            let p = self.call(
                pf,
                &mut [
                    h,
                    self.c32(PROMISE_ALIGN as u64),
                    LLVMConstInt(self.i1t(), 0, 0),
                ],
            );
            self.load(self.ty(ret), p)
        }
    }

    fn sig_of(&self, c: &Callee) -> FnSig {
        match c {
            Callee::Named(n) => self.u.sigs[n].clone(),
            Callee::Module(m, f) => self.u.ifaces[m].funcs[f].clone(),
        }
    }

    /// Function value for a callee: direct, or through the module slot table.
    fn callee_fn(&mut self, c: &Callee) -> Fn {
        match c {
            Callee::Named(n) => self.funcs[n],
            Callee::Module(m, f) => {
                let sig = self.u.ifaces[m].funcs[f].clone();
                let key = (m.clone(), f.clone());
                let slot = match self.slots.iter().position(|s| *s == key) {
                    Some(i) => i,
                    None => {
                        self.slots.push(key);
                        self.slots.len() - 1
                    }
                };
                let fp = self.call_rt("xir_rt_slot", &mut [self.c32(slot as u64)]);
                (fp, self.fn_type(&sig))
            }
        }
    }

    fn call_args(
        &mut self,
        sig: &FnSig,
        args: &[Expr],
        task: Option<LLVMValueRef>,
        region: Option<LLVMValueRef>,
    ) -> Vec<LLVMValueRef> {
        let mut vals = Vec::new();
        if sig.is_async {
            vals.push(task.expect("task handle"));
        }
        if sig.ret.carries_region() {
            vals.push(region.expect("result region"));
        }
        for a in args {
            vals.push(self.expr(a));
        }
        vals
    }

    fn user_call(&mut self, e: &Expr, callee: &Callee, args: &[Expr]) -> LLVMValueRef {
        let sig = self.sig_of(callee);
        let region = sig.ret.carries_region().then(|| self.region_for(e.site));
        if !sig.is_async {
            let f = self.callee_fn(callee);
            let mut vals = self.call_args(&sig, args, None, region);
            return self.call(f, &mut vals);
        }
        let task = self.fs().task;
        let label = self.site_label(e);
        self.call_rt("xir_rt_call_begin", &mut [task, label]);
        let mut vals = self.call_args(&sig, args, Some(task), region);
        let f = self.callee_fn(callee);
        self.set_loc(e.span.line, e.span.col);
        let h = self.call(f, &mut vals);
        let v = self.await_handle(h, &sig.ret);
        self.call_rt("xir_rt_call_end", &mut [task]);
        v
    }

    /// Coroutine that runs a sync function as a task root.
    fn wrapper(&mut self, callee: &Callee) -> Fn {
        let key = match callee {
            Callee::Named(n) => n.clone(),
            Callee::Module(m, f) => format!("{m}.{f}"),
        };
        if let Some(w) = self.wrappers.get(&key) {
            return *w;
        }
        let mut sig = self.sig_of(callee);
        sig.is_async = true;
        let fty = self.fn_type(&sig);
        let saved_f = self.f.take();
        let saved_scope = self.scope;
        let saved_vars = std::mem::take(&mut self.vars);
        unsafe {
            let saved_bb = LLVMGetInsertBlock(self.b);
            let sym = format!("xir.spawn.{key}.{}", self.u.generation);
            let fv = LLVMAddFunction(self.module, cstr(&sym).as_ptr(), fty);
            LLVMSetLinkage(fv, LLVMLinkage::LLVMInternalLinkage);
            self.target_attrs(fv);
            self.enum_attr(fv, LLVMAttributeFunctionIndex, "presplitcoroutine");
            self.subprogram(fv, &sym, &sym, 1, true);
            let name_str = self.string(format!("{sym}\0").as_bytes());
            let entry = LLVMAppendBasicBlockInContext(self.ctx, fv, c"entry".as_ptr());
            let start = LLVMAppendBasicBlockInContext(self.ctx, fv, c"start".as_ptr());
            LLVMPositionBuilderAtEnd(self.alloca_b, entry);
            self.f = Some(FnState {
                name: sym.clone(),
                name_str,
                is_async: true,
                ret: sig.ret.clone(),
                task: LLVMGetParam(fv, 0),
                ret_region: std::ptr::null_mut(),
                frame_region: None,
                nursery: None,
                ret_slot: None,
                exit: std::ptr::null_mut(),
                after_entry: start,
                loops: Vec::new(),
                regions: FnRegions::default(),
                hdl: std::ptr::null_mut(),
                cleanup: std::ptr::null_mut(),
                suspend: std::ptr::null_mut(),
            });
            self.set_loc(1, 1);
            self.begin_coroutine(fv, &sig.ret, entry, start);
            self.at(start);
            let n = LLVMCountParams(fv);
            let mut args: Vec<LLVMValueRef> = (1..n).map(|i| LLVMGetParam(fv, i)).collect();
            let target = self.callee_fn(callee);
            let v = self.call(target, &mut args);
            if sig.ret != Ty::Unit {
                self.store(v, self.fs().ret_slot.unwrap());
            }
            self.suspend(true);
            self.close_entry(entry);
            self.f = saved_f;
            self.scope = saved_scope;
            self.vars = saved_vars;
            LLVMPositionBuilderAtEnd(self.b, saved_bb);
            LLVMPositionBuilderAtEnd(self.alloca_b, LLVMGetEntryBasicBlock(self.cur_fn()));
            self.wrappers.insert(key, (fv, fty));
            (fv, fty)
        }
    }

    fn spawn(&mut self, e: &Expr, call: &Expr) -> LLVMValueRef {
        let ExprKind::Call(callee, args) = &call.kind else {
            unreachable!()
        };
        let sig = self.sig_of(callee);
        let task = self.fs().task;
        let slot = self.fs().nursery.expect("nursery");
        let callee_name = match callee {
            Callee::Named(n) => n.clone(),
            Callee::Module(m, f) => format!("{m}.{f}"),
        };
        let text = format!(
            "{callee_name} spawned at {}@{}:{}:{}\0",
            self.fs().name,
            self.u.trap_path,
            e.span.line,
            e.span.col
        );
        let label = self.string(text.as_bytes());
        let region = sig.ret.carries_region().then(|| self.region_for(e.site));
        let mut vals = Vec::new();
        for a in args {
            vals.push(self.expr(a));
        }
        // the new task becomes current here: module slots resolve with its generation
        let nt = self.call_rt("xir_rt_task_new", &mut [task, slot, label]);
        let f = if sig.is_async {
            self.callee_fn(callee)
        } else {
            self.wrapper(callee)
        };
        let mut all = vec![nt];
        if let Some(r) = region {
            all.push(r);
        }
        all.extend(vals);
        self.set_loc(e.span.line, e.span.col);
        let h = self.call(f, &mut all);
        self.call_rt("xir_rt_task_start", &mut [task, nt, h]);
        nt
    }

    fn lib_variant(&self) -> &'static str {
        match self.u.target.arch() {
            Arch::Aarch64 => "neon",
            Arch::X86_64 if self.u.target.has("avx2") => "avx2",
            Arch::X86_64 => "generic",
        }
    }

    fn lib_call(
        &mut self,
        name: &str,
        ret: LLVMTypeRef,
        args: &mut [LLVMValueRef],
    ) -> LLVMValueRef {
        unsafe {
            let sym = format!("xir_lib_{name}_{}", self.lib_variant());
            let mut ptys: Vec<LLVMTypeRef> = args.iter().map(|a| LLVMTypeOf(*a)).collect();
            let fty = LLVMFunctionType(ret, ptys.as_mut_ptr(), ptys.len() as u32, 0);
            let mut f = LLVMGetNamedFunction(self.module, cstr(&sym).as_ptr());
            if f.is_null() {
                f = LLVMAddFunction(self.module, cstr(&sym).as_ptr(), fty);
                self.enum_attr(f, LLVMAttributeFunctionIndex, "nounwind");
            }
            self.call((f, fty), args)
        }
    }

    fn print_val(&mut self, v: LLVMValueRef, t: &Ty) {
        unsafe {
            let (kind, bits, p, n) = match t {
                Ty::Int(it) => {
                    let w = self.to_i64(v, t);
                    (if it.signed { 0 } else { 1 }, w, self.null(), self.c64(0))
                }
                Ty::F32 | Ty::F64 => {
                    let d = if *t == Ty::F32 {
                        LLVMBuildFPExt(self.b, v, LLVMDoubleTypeInContext(self.ctx), c"".as_ptr())
                    } else {
                        v
                    };
                    (
                        2,
                        LLVMBuildBitCast(self.b, d, self.i64t(), c"".as_ptr()),
                        self.null(),
                        self.c64(0),
                    )
                }
                Ty::Bool => (
                    3,
                    LLVMBuildZExt(self.b, v, self.i64t(), c"".as_ptr()),
                    self.null(),
                    self.c64(0),
                ),
                _ => (4, self.c64(0), self.extract(v, 0), self.extract(v, 1)),
            };
            self.call_rt("xir_rt_print", &mut [self.c32(kind), bits, p, n]);
        }
    }

    fn res_value(&self, t: &Ty, v: LLVMValueRef, err: LLVMValueRef) -> LLVMValueRef {
        let r = self.insert(self.undef(self.ty(t)), v, 0);
        self.insert(r, err, 1)
    }

    fn builtin(&mut self, e: &Expr, name: &str, args: &[Expr]) -> LLVMValueRef {
        unsafe {
            let nm = c"".as_ptr();
            let (line, col) = (e.span.line, e.span.col);
            match name {
                "print" | "println" => {
                    // evaluate every argument first: a suspending argument must not split the output
                    let vals: Vec<LLVMValueRef> = args.iter().map(|a| self.expr(a)).collect();
                    for (v, a) in vals.into_iter().zip(args) {
                        self.print_val(v, &a.ty);
                    }
                    if name == "println" {
                        self.call_rt(
                            "xir_rt_print",
                            &mut [self.c32(5), self.c64(0), self.null(), self.c64(0)],
                        );
                    }
                    std::ptr::null_mut()
                }
                "len" => match &args[0].ty {
                    Ty::Array(_, n) => self.c64(*n),
                    _ => {
                        let v = self.expr(&args[0]);
                        self.extract(v, 1)
                    }
                },
                "buf" => {
                    let nv = self.expr(&args[0]);
                    let n = self.to_i64(nv, &args[0].ty);
                    let nonneg = self.icmp(LLVMIntPredicate::LLVMIntSGE, n, self.c64(0));
                    self.guard(nonneg, Trap::Bounds, line, col);
                    let et = self.ty(&args[1].ty);
                    let it = IntTy {
                        signed: false,
                        bits: 64,
                    };
                    let size = self.checked_arith("mul", it, n, self.c64(self.size_of(et)), e);
                    let val = self.expr(&args[1]);
                    let region = self.region_for(e.site);
                    let p = self.call_rt(
                        "xir_rt_alloc",
                        &mut [region, size, self.c64(self.align_of(et) as u64)],
                    );
                    self.fill(p, et, n, Some(val), None);
                    self.view(p, n)
                }
                "copy" => {
                    let d = self.expr(&args[0]);
                    let s = self.expr(&args[1]);
                    let (dn, sn) = (self.extract(d, 1), self.extract(s, 1));
                    let same = self.icmp(LLVMIntPredicate::LLVMIntEQ, dn, sn);
                    self.guard(same, Trap::Bounds, line, col);
                    let Ty::Buf(et) = &args[0].ty else {
                        unreachable!()
                    };
                    let esz = self.size_of(self.ty(et));
                    let bytes = LLVMBuildMul(self.b, dn, self.c64(esz), nm);
                    let al = self.align_of(self.ty(et));
                    LLVMBuildMemMove(
                        self.b,
                        self.extract(d, 0),
                        al,
                        self.extract(s, 0),
                        al,
                        bytes,
                    );
                    std::ptr::null_mut()
                }
                "now_ns" => self.call_rt("xir_rt_now_ns", &mut []),
                "sleep_ms" => {
                    let n = self.expr(&args[0]);
                    let task = self.fs().task;
                    self.call_rt("xir_rt_sleep", &mut [task, n]);
                    self.suspend(false);
                    std::ptr::null_mut()
                }
                "yield_now" => {
                    let task = self.fs().task;
                    self.call_rt("xir_rt_yield", &mut [task]);
                    self.suspend(false);
                    std::ptr::null_mut()
                }
                "read_file" => {
                    let p = self.expr(&args[0]);
                    let task = self.fs().task;
                    let op = self.call_rt(
                        "xir_rt_read_file",
                        &mut [task, self.extract(p, 0), self.extract(p, 1)],
                    );
                    self.suspend(false);
                    let region = self.region_for(e.site);
                    let op_ptr = self.alloca_ll(self.ptr(), "io.ptr");
                    let op_len = self.alloca_ll(self.i64t(), "io.len");
                    let err =
                        self.call_rt("xir_rt_op_buf", &mut [task, op, region, op_ptr, op_len]);
                    let v = self.view(
                        self.load(self.ptr(), op_ptr),
                        self.load(self.i64t(), op_len),
                    );
                    self.res_value(&e.ty, v, err)
                }
                "write_file" => {
                    let p = self.expr(&args[0]);
                    let d = self.expr(&args[1]);
                    let task = self.fs().task;
                    let mut a = [
                        task,
                        self.extract(p, 0),
                        self.extract(p, 1),
                        self.extract(d, 0),
                        self.extract(d, 1),
                    ];
                    let op = self.call_rt("xir_rt_write_file", &mut a);
                    self.suspend(false);
                    let out = self.alloca_ll(self.i64t(), "io.n");
                    let err = self.call_rt("xir_rt_op_i64", &mut [task, op, out]);
                    let n = self.load(self.i64t(), out);
                    self.res_value(&e.ty, n, err)
                }
                "wait" => {
                    let t = self.expr(&args[0]);
                    let task = self.fs().task;
                    self.wait_until(
                        |cg| cg.call_rt("xir_rt_task_done", &mut [t]),
                        |cg| {
                            cg.call_rt("xir_rt_wait_task", &mut [task, t]);
                        },
                    );
                    let h = self.call_rt("xir_rt_task_root", &mut [t]);
                    self.read_promise(h, &e.ty)
                }
                "is_err" => {
                    let r = self.expr(&args[0]);
                    self.icmp(LLVMIntPredicate::LLVMIntNE, self.extract(r, 1), self.c32(0))
                }
                "err" => {
                    let r = self.expr(&args[0]);
                    self.extract(r, 1)
                }
                "val" => {
                    let r = self.expr(&args[0]);
                    let ok =
                        self.icmp(LLVMIntPredicate::LLVMIntEQ, self.extract(r, 1), self.c32(0));
                    self.guard(ok, Trap::ResErr, line, col);
                    self.extract(r, 0)
                }
                "ok" => {
                    let v = self.expr(&args[0]);
                    self.res_value(&e.ty, v, self.c32(0))
                }
                "fail" => {
                    let c = self.expr(&args[0]);
                    let nz = self.icmp(LLVMIntPredicate::LLVMIntNE, c, self.c32(0));
                    self.guard(nz, Trap::ResErr, line, col);
                    let Ty::Res(inner) = &e.ty else {
                        unreachable!()
                    };
                    let zero = LLVMConstNull(self.ty(inner));
                    self.res_value(&e.ty, zero, c)
                }
                "sort" => {
                    let b = self.expr(&args[0]);
                    let v = self.void();
                    self.lib_call("sort_i64", v, &mut [self.extract(b, 0), self.extract(b, 1)]);
                    std::ptr::null_mut()
                }
                "sum" => {
                    let b = self.expr(&args[0]);
                    let flag = self.alloca_ll(self.i32t(), "sum.ovf");
                    let i64t = self.i64t();
                    let s = self.lib_call(
                        "sum_i64",
                        i64t,
                        &mut [self.extract(b, 0), self.extract(b, 1), flag],
                    );
                    let ok = self.icmp(
                        LLVMIntPredicate::LLVMIntEQ,
                        self.load(self.i32t(), flag),
                        self.c32(0),
                    );
                    self.guard(ok, Trap::Overflow, line, col);
                    s
                }
                "count" => {
                    let b = self.expr(&args[0]);
                    let v = self.expr(&args[1]);
                    let w = LLVMBuildZExt(self.b, v, self.i32t(), nm);
                    let i64t = self.i64t();
                    self.lib_call(
                        "count_u8",
                        i64t,
                        &mut [self.extract(b, 0), self.extract(b, 1), w],
                    )
                }
                "find" | "edit_distance" => {
                    let a = self.expr(&args[0]);
                    let b = self.expr(&args[1]);
                    let i64t = self.i64t();
                    let mut v = [
                        self.extract(a, 0),
                        self.extract(a, 1),
                        self.extract(b, 0),
                        self.extract(b, 1),
                    ];
                    self.lib_call(name, i64t, &mut v)
                }
                _ => unreachable!("builtin {name}"),
            }
        }
    }

    // ---------- expressions ----------

    fn expr(&mut self, e: &Expr) -> LLVMValueRef {
        unsafe {
            let t = self.ty(&e.ty);
            let nm = c"".as_ptr();
            match &e.kind {
                ExprKind::Int(v, _) => match &e.ty {
                    Ty::Int(it) => self.const_int(t, it.bits, *v as i128),
                    _ => LLVMConstReal(t, *v as f64),
                },
                ExprKind::Float(v, _) => LLVMConstReal(t, *v),
                ExprKind::Bool(v) => LLVMConstInt(t, *v as u64, 0),
                ExprKind::Str(s) => {
                    let g = self.string(s);
                    self.view(g, self.c64(s.len() as u64))
                }
                ExprKind::Var(..) | ExprKind::Index(..) => {
                    let (p, pt) = self.place(e);
                    self.load(pt, p)
                }
                ExprKind::Unary(UnOp::Neg, inner) => match (&inner.kind, &e.ty) {
                    (ExprKind::Int(v, _), Ty::Int(it)) => self.const_int(t, it.bits, -(*v as i128)),
                    (ExprKind::Int(v, _), _) => LLVMConstReal(t, -(*v as f64)),
                    (_, Ty::Int(it)) => {
                        let x = self.expr(inner);
                        let it = *it;
                        self.checked_arith("sub", it, LLVMConstInt(t, 0, 0), x, e)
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
                ExprKind::Call(callee, args) => match callee {
                    Callee::Named(n) if !self.u.sigs.contains_key(n) => self.builtin(e, n, args),
                    Callee::Named(n) if self.u.sigs[n].ext => {
                        let f = self.funcs[n];
                        let mut vals: Vec<LLVMValueRef> =
                            args.iter().map(|a| self.expr(a)).collect();
                        self.call(f, &mut vals)
                    }
                    _ => self.user_call(e, callee, args),
                },
                ExprKind::Spawn(call) => self.spawn(e, call),
                ExprKind::Try(inner) => {
                    let r = self.expr(inner);
                    let err = self.extract(r, 1);
                    let is_err = self.icmp(LLVMIntPredicate::LLVMIntNE, err, self.c32(0));
                    let fail_bb = self.new_block("try.err");
                    let ok_bb = self.new_block("try.ok");
                    LLVMBuildCondBr(self.b, is_err, fail_bb, ok_bb);
                    self.at(fail_bb);
                    let ret_ty = self.fs().ret.clone();
                    let Ty::Res(inner_ret) = &ret_ty else {
                        unreachable!()
                    };
                    let out = self.res_value(&ret_ty, LLVMConstNull(self.ty(inner_ret)), err);
                    self.emit_ret(Some(out));
                    self.at(ok_bb);
                    self.extract(r, 0)
                }
                ExprKind::ArrayLit(_) | ExprKind::ArrayRepeat(..) => {
                    unreachable!("array value in scalar context")
                }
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
                self.at(rhs_bb);
                let rv = self.expr(r);
                let rhs_end = LLVMGetInsertBlock(self.b);
                LLVMBuildBr(self.b, end_bb);
                self.at(end_bb);
                let phi = LLVMBuildPhi(self.b, self.i1t(), nm);
                let short = LLVMConstInt(self.i1t(), (op == BinOp::LOr) as u64, 0);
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
                                let is_min =
                                    self.icmp(LLVMIntEQ, a, self.const_int(t, it.bits, it.min()));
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
                        if f.signed {
                            LLVMBuildSExt(self.b, x, tt, nm)
                        } else {
                            LLVMBuildZExt(self.b, x, tt, nm)
                        }
                    } else {
                        x
                    };
                    let mut ok = LLVMConstInt(self.i1t(), 1, 0);
                    if t.bits < f.bits {
                        let back = if t.signed {
                            LLVMBuildSExt(self.b, r, ft, nm)
                        } else {
                            LLVMBuildZExt(self.b, r, ft, nm)
                        };
                        ok = self.icmp(LLVMIntPredicate::LLVMIntEQ, back, x);
                    }
                    if f.signed && !t.signed {
                        let nonneg =
                            self.icmp(LLVMIntPredicate::LLVMIntSGE, x, LLVMConstInt(ft, 0, 0));
                        ok = self.and(ok, nonneg);
                    }
                    if !f.signed && t.signed {
                        let nonneg =
                            self.icmp(LLVMIntPredicate::LLVMIntSGE, r, LLVMConstInt(tt, 0, 0));
                        ok = self.and(ok, nonneg);
                    }
                    self.guard(ok, Trap::Cast, line, col);
                    r
                }
                (Ty::Int(f), Ty::F32 | Ty::F64) => {
                    if f.signed {
                        LLVMBuildSIToFP(self.b, x, tt, nm)
                    } else {
                        LLVMBuildUIToFP(self.b, x, tt, nm)
                    }
                }
                (Ty::F32, Ty::F64) => LLVMBuildFPExt(self.b, x, tt, nm),
                (Ty::F64, Ty::F32) => LLVMBuildFPTrunc(self.b, x, tt, nm),
                (Ty::F32 | Ty::F64, Ty::Int(t)) => {
                    let ft = self.ty(from);
                    let tr = self.intrinsic("llvm.trunc", &mut [ft]);
                    let xt = self.call(tr, &mut [x]);
                    let (lo, hi) = if t.signed {
                        (
                            -(2f64.powi(t.bits as i32 - 1)),
                            2f64.powi(t.bits as i32 - 1),
                        )
                    } else {
                        (0.0, 2f64.powi(t.bits as i32))
                    };
                    use LLVMRealPredicate::*;
                    let ge = self.fcmp(LLVMRealOGE, xt, LLVMConstReal(ft, lo));
                    let lt = self.fcmp(LLVMRealOLT, x, LLVMConstReal(ft, hi));
                    let ok = self.and(ge, lt);
                    self.guard(ok, Trap::Cast, line, col);
                    if t.signed {
                        LLVMBuildFPToSI(self.b, x, tt, nm)
                    } else {
                        LLVMBuildFPToUI(self.b, x, tt, nm)
                    }
                }
                _ => unreachable!("checker rejects cast {from} -> {to}"),
            }
        }
    }

    // ---------- main module support ----------

    /// Entry kind for the runner, and coroutine helpers the runtime calls by symbol.
    fn emit_main_support(&mut self, m: &Module) {
        unsafe {
            let kind = match m.funcs.iter().find(|f| f.name == "main") {
                Some(f) => {
                    let a = self.u.sigs[&f.name].is_async as u64;
                    let r = (f.ret != Ty::Unit) as u64;
                    a * 2 + r
                }
                None => 0,
            };
            let g = LLVMAddGlobal(self.module, self.i32t(), cstr(MAIN_KIND_SYMBOL).as_ptr());
            LLVMSetInitializer(g, self.c32(kind));
            LLVMSetGlobalConstant(g, 1);

            let p = self.ptr();
            let helper = |cg: &mut Self, name: &str, ret: LLVMTypeRef| -> LLVMValueRef {
                let mut params = [p];
                let fty = LLVMFunctionType(ret, params.as_mut_ptr(), 1, 0);
                let f = LLVMAddFunction(cg.module, cstr(name).as_ptr(), fty);
                cg.target_attrs(f);
                let bb = LLVMAppendBasicBlockInContext(cg.ctx, f, c"entry".as_ptr());
                LLVMPositionBuilderAtEnd(cg.b, bb);
                LLVMSetCurrentDebugLocation2(cg.b, std::ptr::null_mut());
                LLVMGetParam(f, 0)
            };
            let h = helper(self, "xir_coro_resume", self.void());
            let rf = self.intrinsic("llvm.coro.resume", &mut []);
            self.call(rf, &mut [h]);
            LLVMBuildRetVoid(self.b);
            let h = helper(self, "xir_coro_destroy", self.void());
            let df = self.intrinsic("llvm.coro.destroy", &mut []);
            self.call(df, &mut [h]);
            LLVMBuildRetVoid(self.b);
            let h = helper(self, "xir_coro_done", self.i32t());
            let dn = self.intrinsic("llvm.coro.done", &mut []);
            let d = self.call(dn, &mut [h]);
            let z = LLVMBuildZExt(self.b, d, self.i32t(), c"".as_ptr());
            LLVMBuildRet(self.b, z);
            let h = helper(self, "xir_coro_promise", self.ptr());
            let pf = self.intrinsic("llvm.coro.promise", &mut []);
            let pr = self.call(
                pf,
                &mut [
                    h,
                    self.c32(PROMISE_ALIGN as u64),
                    LLVMConstInt(self.i1t(), 0, 0),
                ],
            );
            LLVMBuildRet(self.b, pr);
        }
    }
}

fn contains_spawn(b: &Block) -> bool {
    fn e(x: &Expr) -> bool {
        match &x.kind {
            ExprKind::Spawn(_) => true,
            ExprKind::Unary(_, a)
            | ExprKind::Cast(a, _)
            | ExprKind::ArrayRepeat(a, _)
            | ExprKind::Try(a) => e(a),
            ExprKind::Binary(_, a, b) | ExprKind::Index(a, b) => e(a) || e(b),
            ExprKind::Call(_, args) | ExprKind::ArrayLit(args) => args.iter().any(e),
            _ => false,
        }
    }
    fn s(st: &Stmt) -> bool {
        match &st.kind {
            StmtKind::Let { init, .. } => e(init),
            StmtKind::Assign { target, value } => e(target) || e(value),
            StmtKind::If { cond, then, els } => {
                e(cond) || contains_spawn(then) || els.as_ref().is_some_and(contains_spawn)
            }
            StmtKind::While { cond, body, .. } => e(cond) || contains_spawn(body),
            StmtKind::Ret(v) => v.as_ref().is_some_and(e),
            StmtKind::Expr(x) => e(x),
            StmtKind::Block(b) => contains_spawn(b),
            _ => false,
        }
    }
    b.stmts.iter().any(s)
}
