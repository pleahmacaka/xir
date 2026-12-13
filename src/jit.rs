//! ORC LLJIT execution of a verified exb artifact.

use crate::artifact::Artifact;
use crate::codegen::{ENTRY_SYMBOL, TRAP_SYMBOL};
use crate::driver::{self, Lines};
use crate::llvm::{self, check_err, cstr};
use crate::diag;
use llvm_sys::core::*;
use llvm_sys::orc2::lljit::*;
use llvm_sys::orc2::*;
use std::ffi::{CStr, c_char};

/// Runtime trap target. Prints one diagnostic line and exits with 101.
extern "C" fn xir_rt_trap(kind: u32, file: *const c_char, line: u32, col: u32) {
    let file = if file.is_null() { "?".into() } else { unsafe { CStr::from_ptr(file) }.to_string_lossy() };
    let msg = match kind {
        1 => "integer overflow",
        2 => "division by zero",
        3 => "index out of bounds",
        4 => "shift amount out of range",
        5 => "cast value out of range",
        _ => "trap",
    };
    eprintln!("{file}:{line}:{col} R{kind:04} {msg}");
    // libc exit flushes C stdio buffers written by ext fn calls
    std::process::exit(101);
}

enum Entry {
    Unit,
    I32,
}

/// JIT-compile and run `main`. Returns the process exit code.
pub fn run(art: &Artifact, file: &str) -> Result<i32, Lines> {
    let jit_err = |e: String| vec![diag::line(file, "E0501", &e)];
    let t = &art.target;
    let tm = llvm::target_machine(&t.triple, &t.cpu, &t.features, true).map_err(jit_err)?;
    unsafe {
        let builder = LLVMOrcCreateLLJITBuilder();
        LLVMOrcLLJITBuilderSetJITTargetMachineBuilder(builder, LLVMOrcJITTargetMachineBuilderCreateFromTargetMachine(tm));
        let mut jit = std::ptr::null_mut();
        check_err(LLVMOrcCreateLLJIT(&mut jit, builder)).map_err(jit_err)?;
        let jd = LLVMOrcLLJITGetMainJITDylib(jit);

        // C ABI FFI: `ext fn` resolves against symbols exported by this process (libc, ...)
        let mut generator = std::ptr::null_mut();
        check_err(LLVMOrcCreateDynamicLibrarySearchGeneratorForProcess(
            &mut generator,
            LLVMOrcLLJITGetGlobalPrefix(jit),
            None,
            std::ptr::null_mut(),
        ))
        .map_err(jit_err)?;
        LLVMOrcJITDylibAddGenerator(jd, generator);

        let mut rt = [LLVMOrcCSymbolMapPair {
            Name: LLVMOrcLLJITMangleAndIntern(jit, cstr(TRAP_SYMBOL).as_ptr()),
            Sym: LLVMJITEvaluatedSymbol {
                Address: xir_rt_trap as *const () as usize as u64,
                Flags: LLVMJITSymbolFlags {
                    GenericFlags: LLVMJITSymbolGenericFlags::LLVMJITSymbolGenericFlagsExported as u8
                        | LLVMJITSymbolGenericFlags::LLVMJITSymbolGenericFlagsCallable as u8,
                    TargetFlags: 0,
                },
            },
        }];
        check_err(LLVMOrcJITDylibDefine(jd, LLVMOrcAbsoluteSymbols(rt.as_mut_ptr(), 1))).map_err(jit_err)?;

        let tsc = LLVMOrcCreateNewThreadSafeContext();
        let module = driver::load_module(art, LLVMOrcThreadSafeContextGetContext(tsc), file)?;
        let main_fn = LLVMGetNamedFunction(module, cstr(ENTRY_SYMBOL).as_ptr());
        if main_fn.is_null() {
            return Err(vec![diag::line(file, "E0220", "no `main` function")]);
        }
        let ret = LLVMGetReturnType(LLVMGlobalGetValueType(main_fn));
        let entry = if LLVMGetTypeKind(ret) == llvm_sys::LLVMTypeKind::LLVMVoidTypeKind { Entry::Unit } else { Entry::I32 };
        let tsm = LLVMOrcCreateNewThreadSafeModule(module, tsc);
        LLVMOrcDisposeThreadSafeContext(tsc);
        check_err(LLVMOrcLLJITAddLLVMIRModule(jit, jd, tsm)).map_err(jit_err)?;

        let mut addr = 0;
        check_err(LLVMOrcLLJITLookup(jit, &mut addr, cstr(ENTRY_SYMBOL).as_ptr())).map_err(jit_err)?;
        let code = match entry {
            Entry::Unit => {
                let f: extern "C" fn() = std::mem::transmute(addr as usize);
                f();
                0
            }
            Entry::I32 => {
                let f: extern "C" fn() -> i32 = std::mem::transmute(addr as usize);
                f()
            }
        };
        check_err(LLVMOrcDisposeLLJIT(jit)).map_err(jit_err)?;
        Ok(code)
    }
}
