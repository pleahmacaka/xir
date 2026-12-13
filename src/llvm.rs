//! Thin helpers over llvm-sys: C strings, owned messages, error conversion,
//! target registration and target machine creation.

use llvm_sys::core::*;
use llvm_sys::error::*;
use llvm_sys::prelude::*;
use llvm_sys::target::*;
use llvm_sys::target_machine::*;
use std::ffi::{CStr, CString, c_char};
use std::sync::Once;

pub fn cstr(s: &str) -> CString {
    CString::new(s).expect("interior NUL")
}

/// Take ownership of an LLVM-allocated message (LLVMDisposeMessage).
pub unsafe fn take_msg(p: *mut c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
    unsafe { LLVMDisposeMessage(p) };
    s
}

pub unsafe fn borrowed(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

pub fn check_err(e: LLVMErrorRef) -> Result<(), String> {
    if e.is_null() {
        return Ok(());
    }
    unsafe {
        let m = LLVMGetErrorMessage(e);
        let s = CStr::from_ptr(m).to_string_lossy().into_owned();
        LLVMDisposeErrorMessage(m);
        Err(s)
    }
}

/// Register the backends Xir supports (x86_64, aarch64).
pub fn init_targets() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        LLVMInitializeX86TargetInfo();
        LLVMInitializeX86Target();
        LLVMInitializeX86TargetMC();
        LLVMInitializeX86AsmPrinter();
        LLVMInitializeAArch64TargetInfo();
        LLVMInitializeAArch64Target();
        LLVMInitializeAArch64TargetMC();
        LLVMInitializeAArch64AsmPrinter();
    });
}

pub fn target_machine(
    triple: &str,
    cpu: &str,
    features: &str,
    jit: bool,
) -> Result<LLVMTargetMachineRef, String> {
    init_targets();
    let t = cstr(triple);
    unsafe {
        let mut target = std::ptr::null_mut();
        let mut err = std::ptr::null_mut();
        if LLVMGetTargetFromTriple(t.as_ptr(), &mut target, &mut err) != 0 {
            return Err(take_msg(err));
        }
        let tm = LLVMCreateTargetMachine(
            target,
            t.as_ptr(),
            cstr(cpu).as_ptr(),
            cstr(features).as_ptr(),
            LLVMCodeGenOptLevel::LLVMCodeGenLevelAggressive,
            LLVMRelocMode::LLVMRelocPIC,
            if jit {
                LLVMCodeModel::LLVMCodeModelJITDefault
            } else {
                LLVMCodeModel::LLVMCodeModelDefault
            },
        );
        if tm.is_null() {
            return Err(format!("cannot create target machine for {triple}"));
        }
        Ok(tm)
    }
}

pub fn host_triple() -> String {
    unsafe {
        let raw = LLVMGetDefaultTargetTriple();
        let norm = LLVMNormalizeTargetTriple(raw);
        LLVMDisposeMessage(raw);
        take_msg(norm)
    }
}

pub fn normalize_triple(t: &str) -> String {
    unsafe { take_msg(LLVMNormalizeTargetTriple(cstr(t).as_ptr())) }
}

pub fn host_cpu() -> String {
    unsafe { take_msg(LLVMGetHostCPUName()) }
}

pub fn host_features() -> String {
    unsafe { take_msg(LLVMGetHostCPUFeatures()) }
}

pub fn module_to_string(m: LLVMModuleRef) -> String {
    unsafe { take_msg(LLVMPrintModuleToString(m)) }
}
