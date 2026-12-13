//! Pipeline: source -> own checks -> LLVM IR -> verify -> O3 -> verify -> exb.
//! And the artifact side: exb -> verify + target match -> IR text.

use crate::artifact::Artifact;
use crate::ast::Module;
use crate::codegen;
use crate::diag::{self, Diags};
use crate::llvm::{self, take_msg};
use crate::target::Target;
use crate::{check, lex, parse};
use llvm_sys::analysis::{LLVMVerifierFailureAction, LLVMVerifyModule};
use llvm_sys::bit_reader::LLVMParseBitcodeInContext2;
use llvm_sys::bit_writer::LLVMWriteBitcodeToMemoryBuffer;
use llvm_sys::core::*;
use llvm_sys::prelude::*;
use llvm_sys::target::LLVMDisposeTargetData;
use llvm_sys::target_machine::*;
use llvm_sys::transforms::pass_builder::*;

/// One diagnostic line per item, already formatted.
pub type Lines = Vec<String>;

pub fn frontend(src: &str, file: &str) -> Result<Module, String> {
    let mut d = Diags::default();
    let toks = lex::lex(src, &mut d);
    if !d.is_empty() {
        return Err(d.render(file));
    }
    let mut m = parse::parse(toks, &mut d);
    if d.is_empty() {
        check::check(&mut m, &mut d);
    }
    if d.is_empty() { Ok(m) } else { Err(d.render(file)) }
}

pub fn build(m: &Module, target: &Target, fs_allow: &[String], file: &str) -> Result<Artifact, Lines> {
    let path = std::path::Path::new(file);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| file.to_string());
    let dir = std::fs::canonicalize(path)
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let tm = llvm::target_machine(&target.triple, &target.cpu, &target.features, false)
        .map_err(|e| vec![diag::line(file, "E0301", &e)])?;
    unsafe {
        let td = LLVMCreateTargetDataLayout(tm);
        let ctx = LLVMContextCreate();
        let module = codegen::emit(m, &name, &dir, file, target, td, ctx);
        let result = (|| {
            verify_module(module, file)?;
            let opts = LLVMCreatePassBuilderOptions();
            let err = LLVMRunPasses(module, c"default<O3>".as_ptr(), tm, opts);
            LLVMDisposePassBuilderOptions(opts);
            llvm::check_err(err).map_err(|e| vec![diag::line(file, "E0402", &format!("optimizer: {e}"))])?;
            verify_module(module, file)?;
            let buf = LLVMWriteBitcodeToMemoryBuffer(module);
            let bytes = std::slice::from_raw_parts(LLVMGetBufferStart(buf) as *const u8, LLVMGetBufferSize(buf)).to_vec();
            LLVMDisposeMemoryBuffer(buf);
            Ok(Artifact { target: target.clone(), fs_allow: fs_allow.to_vec(), source: file.to_string(), bitcode: bytes })
        })();
        LLVMDisposeModule(module);
        LLVMContextDispose(ctx);
        LLVMDisposeTargetData(td);
        LLVMDisposeTargetMachine(tm);
        result
    }
}

/// Run the LLVM verifier; each verifier message (plus its indented IR lines) becomes one item.
fn verify_module(m: LLVMModuleRef, file: &str) -> Result<(), Lines> {
    unsafe {
        let mut msg = std::ptr::null_mut();
        let bad = LLVMVerifyModule(m, LLVMVerifierFailureAction::LLVMReturnStatusAction, &mut msg) != 0;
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

/// Parse artifact bitcode into `ctx`.
pub fn load_module(art: &Artifact, ctx: LLVMContextRef, file: &str) -> Result<LLVMModuleRef, Lines> {
    unsafe {
        let buf = LLVMCreateMemoryBufferWithMemoryRangeCopy(art.bitcode.as_ptr().cast(), art.bitcode.len(), c"exb".as_ptr());
        let mut m = std::ptr::null_mut();
        let failed = LLVMParseBitcodeInContext2(ctx, buf, &mut m) != 0;
        LLVMDisposeMemoryBuffer(buf);
        if failed {
            return Err(vec![diag::line(file, "E0401", "bitcode does not parse")]);
        }
        Ok(m)
    }
}

/// Verifier + metadata consistency + target match against the destination.
pub fn verify_artifact(art: &Artifact, dest: &Target, file: &str) -> Result<(), Lines> {
    art.target.validate().map_err(|e| vec![diag::line(file, e.code, &e.msg)])?;
    unsafe {
        let ctx = LLVMContextCreate();
        let r = (|| {
            let m = load_module(art, ctx, file)?;
            let r = verify_module(m, file).and_then(|_| metadata_matches(m, art, file));
            LLVMDisposeModule(m);
            r
        })();
        LLVMContextDispose(ctx);
        r?;
    }
    art.target.check_runs_on(dest).map_err(|e| vec![diag::line(file, "E0303", &e)])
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
                let a = LLVMGetStringAttributeAtIndex(f, llvm_sys::LLVMAttributeFunctionIndex, key.as_ptr().cast(), key.len() as u32);
                let mut len = 0u32;
                let cpu = if a.is_null() {
                    String::new()
                } else {
                    let p = LLVMGetStringAttributeValue(a, &mut len);
                    String::from_utf8_lossy(std::slice::from_raw_parts(p as *const u8, len as usize)).into_owned()
                };
                if cpu != art.target.cpu {
                    let mut n = 0usize;
                    let fname = String::from_utf8_lossy(std::slice::from_raw_parts(LLVMGetValueName2(f, &mut n) as *const u8, n)).into_owned();
                    let msg = format!("function {fname} has target-cpu `{cpu}` but header says {}", art.target.cpu);
                    return Err(vec![diag::line(file, "E0403", &msg)]);
                }
            }
            f = LLVMGetNextFunction(f);
        }
        Ok(())
    }
}

pub fn ir_text(art: &Artifact, file: &str) -> Result<String, Lines> {
    unsafe {
        let ctx = LLVMContextCreate();
        let r = load_module(art, ctx, file).map(|m| {
            let s = llvm::module_to_string(m);
            LLVMDisposeModule(m);
            s
        });
        LLVMContextDispose(ctx);
        r
    }
}

pub fn read_artifact(path: &str) -> Result<Artifact, Lines> {
    let bytes = std::fs::read(path).map_err(|e| vec![diag::line(path, "E0404", &e.to_string())])?;
    Artifact::decode(&bytes).map_err(|e| vec![diag::line(path, "E0401", &e)])
}
