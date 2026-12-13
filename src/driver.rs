//! Pipeline: source -> own checks (names, types, async, regions) -> LLVM IR ->
//! verify -> O3 -> verify -> exb. And the artifact side: exb -> verify + target
//! match -> IR text. A program is the main file plus the modules it `use`s.

use crate::artifact::{Artifact, ModBlob};
use crate::ast::{Block, Callee, Expr, ExprKind, Module, Stmt, StmtKind};
use crate::check::{Iface, Sigs};
use crate::codegen::{self, SlotTable};
use crate::diag::{self, Diags};
use crate::llvm::{self, take_msg};
use crate::regions::{self, Regions};
use crate::sandbox::Allow;
use crate::target::Target;
use crate::{check, lex, parse};
use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyModule};
use llvm_sys::bit_reader::LLVMParseBitcodeInContext2;
use llvm_sys::bit_writer::LLVMWriteBitcodeToMemoryBuffer;
use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target::{LLVMDisposeTargetData, LLVMTargetDataRef};
use llvm_sys::target_machine::*;
use llvm_sys::transforms::pass_builder::*;
use std::collections::HashMap;
use std::time::Instant;

/// One diagnostic line per item, already formatted.
pub type Lines = Vec<String>;

/// A checked source file.
pub struct Source {
    /// "main" or the module name.
    pub name: String,
    /// Path as shown in diagnostics.
    pub path: String,
    /// blake3 of the source text this was checked from.
    pub hash: String,
    pub ast: Module,
    pub sigs: Sigs,
    pub regions: Regions,
    pub iface: Iface,
}

pub struct Program {
    pub main: Source,
    pub mods: Vec<Source>,
    pub ifaces: HashMap<String, Iface>,
}

/// Stage timings in nanoseconds, filled when measuring (`xir bench`).
#[derive(Default, Clone, Debug)]
pub struct Timings {
    pub front: u64,
    pub codegen: u64,
    pub opt: u64,
}

fn front_unit(
    src: &str,
    path: &str,
    name: &str,
    ifaces: &HashMap<String, Iface>,
) -> Result<Source, String> {
    let mut d = Diags::default();
    let toks = lex::lex(src, &mut d);
    if !d.is_empty() {
        return Err(d.render(path));
    }
    let mut m = parse::parse(toks, &mut d);
    if !d.is_empty() {
        return Err(d.render(path));
    }
    let mut sigs = check::check(&mut m, ifaces, name != "main", &mut d);
    if !d.is_empty() {
        return Err(d.render(path));
    }
    let regions = regions::infer(&m, &mut sigs, ifaces, &mut d);
    if !d.is_empty() {
        return Err(d.render(path));
    }
    let iface = Iface {
        funcs: sigs
            .iter()
            .filter(|(_, s)| !s.ext)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    };
    Ok(Source {
        name: name.to_string(),
        path: path.to_string(),
        hash: source_hash(src),
        ast: m,
        sigs,
        regions,
        iface,
    })
}

pub fn module_path(main_file: &str, name: &str) -> String {
    let dir = std::path::Path::new(main_file)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    dir.join(format!("{name}.xr"))
        .to_string_lossy()
        .into_owned()
}

pub fn source_hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

/// Check a module file on its own (it may not `use` others).
pub fn front_module(name: &str, path: &str) -> Result<Source, String> {
    let src =
        std::fs::read_to_string(path).map_err(|e| diag::line(path, "E0404", &e.to_string()))?;
    front_unit(&src, path, name, &HashMap::new())
}

/// Lex, parse and check the main file and every module it uses.
pub fn frontend(src: &str, file: &str) -> Result<Program, String> {
    // modules first: the main file is checked against their interfaces
    let mut d = Diags::default();
    let toks = lex::lex(src, &mut d);
    if !d.is_empty() {
        return Err(d.render(file));
    }
    let uses = parse::parse(toks, &mut d).uses;
    let mut mods = Vec::new();
    let mut ifaces = HashMap::new();
    let mut errs = String::new();
    for (u, _) in &uses {
        let path = module_path(file, u);
        if !std::path::Path::new(&path).exists() || ifaces.contains_key(u) {
            continue; // reported by the checker (E0903) or a duplicate `use`
        }
        match front_module(u, &path) {
            Ok(s) => {
                ifaces.insert(u.clone(), s.iface.clone());
                mods.push(s);
            }
            Err(e) => errs.push_str(&e),
        }
    }
    if !errs.is_empty() {
        return Err(errs);
    }
    let main = front_unit(src, file, "main", &ifaces)?;
    Ok(Program { main, mods, ifaces })
}

// ---------- E0801: constant paths outside the fs allow-list ----------

fn fs_check_expr(e: &Expr, allow: &[String], d: &mut Diags) {
    match &e.kind {
        ExprKind::Call(Callee::Named(n), args) if (n == "read_file" || n == "write_file") => {
            if let Some(Expr {
                kind: ExprKind::Str(p),
                span,
                ..
            }) = args.first()
            {
                let p = String::from_utf8_lossy(p);
                if allow.is_empty() {
                    d.err(
                        *span,
                        "E0801",
                        format!("`{p}`: this build grants no file access; add --fs-allow <dir>"),
                    );
                } else if p.starts_with('/') && !Allow::allows_literal(allow, &p) {
                    d.err(
                        *span,
                        "E0801",
                        format!("`{p}` is outside the fs allow-list ({})", allow.join(", ")),
                    );
                }
            }
            for a in args {
                fs_check_expr(a, allow, d);
            }
        }
        ExprKind::Call(_, args) | ExprKind::ArrayLit(args) => {
            args.iter().for_each(|a| fs_check_expr(a, allow, d))
        }
        ExprKind::Unary(_, a)
        | ExprKind::Cast(a, _)
        | ExprKind::ArrayRepeat(a, _)
        | ExprKind::Try(a)
        | ExprKind::Spawn(a) => fs_check_expr(a, allow, d),
        ExprKind::Binary(_, a, b) | ExprKind::Index(a, b) => {
            fs_check_expr(a, allow, d);
            fs_check_expr(b, allow, d);
        }
        _ => {}
    }
}

fn fs_check_block(b: &Block, allow: &[String], d: &mut Diags) {
    for s in &b.stmts {
        fs_check_stmt(s, allow, d);
    }
}

fn fs_check_stmt(s: &Stmt, allow: &[String], d: &mut Diags) {
    match &s.kind {
        StmtKind::Let { init, .. } => fs_check_expr(init, allow, d),
        StmtKind::Assign { target, value } => {
            fs_check_expr(target, allow, d);
            fs_check_expr(value, allow, d);
        }
        StmtKind::If { cond, then, els } => {
            fs_check_expr(cond, allow, d);
            fs_check_block(then, allow, d);
            if let Some(e) = els {
                fs_check_block(e, allow, d);
            }
        }
        StmtKind::While { cond, body, .. } => {
            fs_check_expr(cond, allow, d);
            fs_check_block(body, allow, d);
        }
        StmtKind::Ret(Some(e)) | StmtKind::Expr(e) => fs_check_expr(e, allow, d),
        StmtKind::Block(b) => fs_check_block(b, allow, d),
        _ => {}
    }
}

fn fs_check(src: &Source, allow: &[String]) -> Result<(), Lines> {
    let mut d = Diags::default();
    for f in &src.ast.funcs {
        if let Some(b) = &f.body {
            fs_check_block(b, allow, &mut d);
        }
    }
    if d.is_empty() {
        Ok(())
    } else {
        Err(d.render(&src.path).lines().map(String::from).collect())
    }
}

// ---------- LLVM ----------

fn names(file: &str) -> (String, String) {
    let path = std::path::Path::new(file);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| file.to_string());
    let dir = std::fs::canonicalize(path)
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_string_lossy().into_owned()))
        .unwrap_or_default();
    (name, dir)
}

/// Emit, verify, optimize and serialize one source file at a module generation.
#[allow(clippy::too_many_arguments)]
fn emit_unit(
    src: &Source,
    generation: u32,
    ifaces: &HashMap<String, Iface>,
    target: &Target,
    tm: LLVMTargetMachineRef,
    td: LLVMTargetDataRef,
    t: &mut Timings,
) -> Result<(Vec<u8>, SlotTable), Lines> {
    let (name, dir) = names(&src.path);
    let unit = codegen::Unit {
        module: &src.name,
        generation,
        src_name: &name,
        src_dir: &dir,
        trap_path: &src.path,
        target,
        sigs: &src.sigs,
        regions: &src.regions,
        ifaces,
    };
    unsafe {
        let ctx = LLVMContextCreate();
        let t0 = Instant::now();
        let (module, slots) = codegen::emit(&unit, &src.ast, td, ctx);
        t.codegen += t0.elapsed().as_nanos() as u64;
        let file = &src.path;
        let result = (|| -> Result<Vec<u8>, Lines> {
            verify_module(module, file)?;
            let t1 = Instant::now();
            let opts = LLVMCreatePassBuilderOptions();
            let err = LLVMRunPasses(module, c"default<O3>".as_ptr(), tm, opts);
            LLVMDisposePassBuilderOptions(opts);
            llvm::check_err(err)
                .map_err(|e| vec![diag::line(file, "E0402", &format!("optimizer: {e}"))])?;
            t.opt += t1.elapsed().as_nanos() as u64;
            verify_module(module, file)?;
            let buf = LLVMWriteBitcodeToMemoryBuffer(module);
            let bytes = std::slice::from_raw_parts(
                LLVMGetBufferStart(buf) as *const u8,
                LLVMGetBufferSize(buf),
            )
            .to_vec();
            LLVMDisposeMemoryBuffer(buf);
            Ok(bytes)
        })();
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
        Ok((result?, slots))
    }
}

fn with_tm<R>(
    target: &Target,
    file: &str,
    f: impl FnOnce(LLVMTargetMachineRef, LLVMTargetDataRef) -> Result<R, Lines>,
) -> Result<R, Lines> {
    let tm = llvm::target_machine(&target.triple, &target.cpu, &target.features, false)
        .map_err(|e| vec![diag::line(file, "E0301", &e)])?;
    unsafe {
        let td = LLVMCreateTargetDataLayout(tm);
        let r = f(tm, td);
        LLVMDisposeTargetData(td);
        LLVMDisposeTargetMachine(tm);
        r
    }
}

pub fn build(
    p: &Program,
    target: &Target,
    fs_allow: &[String],
    file: &str,
    t: &mut Timings,
) -> Result<Artifact, Lines> {
    let mut errs = Vec::new();
    for s in std::iter::once(&p.main).chain(&p.mods) {
        if let Err(e) = fs_check(s, fs_allow) {
            errs.extend(e);
        }
    }
    if !errs.is_empty() {
        return Err(errs);
    }
    with_tm(target, file, |tm, td| {
        let (bitcode, slots) = emit_unit(&p.main, 0, &p.ifaces, target, tm, td, t)?;
        let mut mods = Vec::new();
        for m in &p.mods {
            let (bc, _) = emit_unit(m, 0, &p.ifaces, target, tm, td, t)?;
            let abs = std::fs::canonicalize(&m.path)
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_else(|_| m.path.clone());
            mods.push(ModBlob {
                name: m.name.clone(),
                path: abs,
                hash: m.hash.clone(),
                iface: m.iface.signature(),
                bitcode: bc,
            });
        }
        Ok(Artifact {
            target: target.clone(),
            fs_allow: fs_allow.to_vec(),
            source: file.to_string(),
            slots,
            bitcode,
            mods,
        })
    })
}

/// Compile a new generation of a module from `text` for replacement. Its
/// interface must be unchanged.
pub fn rebuild_module(
    blob: &ModBlob,
    text: &str,
    generation: u32,
    target: &Target,
    fs_allow: &[String],
) -> Result<Vec<u8>, String> {
    let src = front_unit(text, &blob.path, &blob.name, &HashMap::new())?;
    let sig = src.iface.signature();
    if sig != blob.iface {
        return Err(diag::line(
            &blob.path,
            "E0901",
            &format!(
                "interface of module `{}` changed; replacement keeps the running one.\n  was: {}\n  now: {sig}",
                blob.name, blob.iface
            ),
        ));
    }
    fs_check(&src, fs_allow).map_err(|l| l.join("\n"))?;
    let mut t = Timings::default();
    with_tm(target, &blob.path, |tm, td| {
        emit_unit(&src, generation, &HashMap::new(), target, tm, td, &mut t)
    })
    .map(|(bc, _)| bc)
    .map_err(|l| l.join("\n"))
}

/// Run the LLVM verifier; each verifier message (plus its indented IR lines) becomes one item.
fn verify_module(m: LLVMModuleRef, file: &str) -> Result<(), Lines> {
    unsafe {
        let mut msg = std::ptr::null_mut();
        let bad = LLVMVerifyModule(
            m,
            LLVMVerifierFailureAction::LLVMReturnStatusAction,
            &mut msg,
        ) != 0;
        let text = take_msg(msg);
        if !bad {
            return Ok(());
        }
        let mut items: Vec<String> = Vec::new();
        for l in text.lines().filter(|l| !l.trim().is_empty()) {
            match items.last_mut() {
                Some(last) if l.starts_with(' ') || l.starts_with('%') || l.starts_with('!') => {
                    last.push_str(" | ");
                    last.push_str(l.trim());
                }
                _ => items.push(l.trim().to_string()),
            }
        }
        Err(items.iter().map(|i| diag::line(file, "E0402", i)).collect())
    }
}

/// Parse bitcode into `ctx`.
pub fn load_bitcode(
    bitcode: &[u8],
    ctx: LLVMContextRef,
    file: &str,
) -> Result<LLVMModuleRef, Lines> {
    unsafe {
        let buf = LLVMCreateMemoryBufferWithMemoryRangeCopy(
            bitcode.as_ptr().cast(),
            bitcode.len(),
            c"exb".as_ptr(),
        );
        let mut m = std::ptr::null_mut();
        let failed = LLVMParseBitcodeInContext2(ctx, buf, &mut m) != 0;
        LLVMDisposeMemoryBuffer(buf);
        if failed {
            return Err(vec![diag::line(file, "E0401", "bitcode does not parse")]);
        }
        Ok(m)
    }
}

fn all_bitcode(art: &Artifact) -> Vec<(&str, &[u8])> {
    let mut v: Vec<(&str, &[u8])> = vec![("main", &art.bitcode)];
    v.extend(
        art.mods
            .iter()
            .map(|m| (m.name.as_str(), m.bitcode.as_slice())),
    );
    v
}

/// Verifier + metadata consistency + target match against the destination.
pub fn verify_artifact(art: &Artifact, dest: &Target, file: &str) -> Result<(), Lines> {
    art.target
        .validate()
        .map_err(|e| vec![diag::line(file, e.code, &e.msg)])?;
    for (_, bc) in all_bitcode(art) {
        unsafe {
            let ctx = LLVMContextCreate();
            let r = (|| {
                let m = load_bitcode(bc, ctx, file)?;
                let r = verify_module(m, file).and_then(|_| metadata_matches(m, art, file));
                LLVMDisposeModule(m);
                r
            })();
            LLVMContextDispose(ctx);
            r?;
        }
    }
    art.target
        .check_runs_on(dest)
        .map_err(|e| vec![diag::line(file, "E0303", &e)])
}

fn metadata_matches(m: LLVMModuleRef, art: &Artifact, file: &str) -> Result<(), Lines> {
    unsafe {
        let triple = llvm::borrowed(LLVMGetTarget(m));
        if triple != art.target.triple {
            let msg = format!("IR triple {triple} but header says {}", art.target.triple);
            return Err(vec![diag::line(file, "E0403", &msg)]);
        }
        let mut f = LLVMGetFirstFunction(m);
        let key = "target-cpu";
        while !f.is_null() {
            if LLVMCountBasicBlocks(f) > 0 {
                let a = LLVMGetStringAttributeAtIndex(
                    f,
                    llvm_sys::LLVMAttributeFunctionIndex,
                    key.as_ptr().cast(),
                    key.len() as u32,
                );
                let mut len = 0u32;
                let cpu = if a.is_null() {
                    String::new()
                } else {
                    let p = LLVMGetStringAttributeValue(a, &mut len);
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        p as *const u8,
                        len as usize,
                    ))
                    .into_owned()
                };
                if cpu != art.target.cpu {
                    let mut n = 0usize;
                    let fname = String::from_utf8_lossy(std::slice::from_raw_parts(
                        LLVMGetValueName2(f, &mut n) as *const u8,
                        n,
                    ))
                    .into_owned();
                    let msg = format!(
                        "function {fname} has target-cpu `{cpu}` but header says {}",
                        art.target.cpu
                    );
                    return Err(vec![diag::line(file, "E0403", &msg)]);
                }
            }
            f = LLVMGetNextFunction(f);
        }
        Ok(())
    }
}

pub fn ir_text(art: &Artifact, file: &str) -> Result<String, Lines> {
    let mut out = String::new();
    for (name, bc) in all_bitcode(art) {
        unsafe {
            let ctx = LLVMContextCreate();
            let r = load_bitcode(bc, ctx, file).map(|m| {
                let s = llvm::module_to_string(m);
                LLVMDisposeModule(m);
                s
            });
            LLVMContextDispose(ctx);
            if name != "main" {
                out.push_str(&format!("\n; ---------- module {name} ----------\n"));
            }
            out.push_str(&r?);
        }
    }
    Ok(out)
}

pub fn read_artifact(path: &str) -> Result<Artifact, Lines> {
    let bytes = std::fs::read(path).map_err(|e| vec![diag::line(path, "E0404", &e.to_string())])?;
    Artifact::decode(&bytes).map_err(|e| vec![diag::line(path, "E0401", &e)])
}
