//! ORC LLJIT execution of a verified exb artifact.
//!
//! - Runtime and library symbols are defined as absolute symbols; `ext fn`
//!   resolves against the process (libc, ...).
//! - Cached objects: machine code for each bitcode is cached on disk under a
//!   blake3 key of (xir version, target, bitcode); a cached run skips LLVM codegen.
//! - Each `use`d module generation lives under its own ResourceTracker, so a
//!   replaced generation is removed once no task refers to it.

use crate::artifact::Artifact;
use crate::codegen::{ENTRY_SYMBOL, MAIN_KIND_SYMBOL, module_symbol};
use crate::diag;
use crate::driver::{self, Lines};
use crate::llvm::{self, check_err, cstr};
use crate::rt::{self, Config, Gen, Helpers, ModState};
use llvm_sys::core::*;
use llvm_sys::orc2::lljit::*;
use llvm_sys::orc2::*;
use llvm_sys::target_machine::*;
use std::time::Instant;

pub struct RunOpts {
    pub seed: Option<u64>,
    pub prof: bool,
    pub trace: Option<String>,
    pub cache: bool,
}

#[derive(Default, Debug, Clone)]
pub struct RunStats {
    /// "cold" (compiled now) or "cached" (machine code from the cache), "ir" without cache.
    pub jit: &'static str,
    pub jit_ns: u64,
    pub run_ns: u64,
}

struct Jit {
    jit: LLVMOrcLLJITRef,
    jd: LLVMOrcJITDylibRef,
}

pub fn cache_dir() -> std::path::PathBuf {
    if let Some(d) = std::env::var_os("XIR_CACHE_DIR") {
        return d.into();
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".cache")))
        .unwrap_or_else(|| "/tmp".into());
    base.join("xir")
}

fn cache_key(art: &Artifact, bitcode: &[u8]) -> String {
    let mut h = blake3::Hasher::new();
    h.update(env!("CARGO_PKG_VERSION").as_bytes());
    for s in [&art.target.triple, &art.target.cpu, &art.target.features] {
        h.update(s.as_bytes());
        h.update(&[0]);
    }
    h.update(bitcode);
    h.finalize().to_hex().to_string()
}

/// Machine code for `bitcode`, from the cache or compiled now. Returns (object, was_cached).
fn object_for(art: &Artifact, bitcode: &[u8], file: &str) -> Result<(Vec<u8>, bool), Lines> {
    let path = cache_dir().join(format!("{}.o", cache_key(art, bitcode)));
    if let Ok(obj) = std::fs::read(&path) {
        return Ok((obj, true));
    }
    let t = &art.target;
    let tm = llvm::target_machine(&t.triple, &t.cpu, &t.features, true)
        .map_err(|e| vec![diag::line(file, "E0501", &e)])?;
    let obj = unsafe {
        let ctx = LLVMContextCreate();
        let m = driver::load_bitcode(bitcode, ctx, file);
        let r = m.and_then(|m| {
            let mut err = std::ptr::null_mut();
            let mut buf = std::ptr::null_mut();
            let failed = LLVMTargetMachineEmitToMemoryBuffer(
                tm,
                m,
                LLVMCodeGenFileType::LLVMObjectFile,
                &mut err,
                &mut buf,
            ) != 0;
            LLVMDisposeModule(m);
            if failed {
                return Err(vec![diag::line(file, "E0501", &llvm::take_msg(err))]);
            }
            let bytes = std::slice::from_raw_parts(
                LLVMGetBufferStart(buf) as *const u8,
                LLVMGetBufferSize(buf),
            )
            .to_vec();
            LLVMDisposeMemoryBuffer(buf);
            Ok(bytes)
        });
        LLVMContextDispose(ctx);
        LLVMDisposeTargetMachine(tm);
        r?
    };
    // best effort: a read-only cache only costs speed
    let _ = std::fs::create_dir_all(cache_dir());
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&tmp, &obj).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
    Ok((obj, false))
}

impl Jit {
    fn new(art: &Artifact, file: &str) -> Result<Jit, Lines> {
        let jit_err = |e: String| vec![diag::line(file, "E0501", &e)];
        let t = &art.target;
        let tm = llvm::target_machine(&t.triple, &t.cpu, &t.features, true).map_err(jit_err)?;
        unsafe {
            let builder = LLVMOrcCreateLLJITBuilder();
            LLVMOrcLLJITBuilderSetJITTargetMachineBuilder(
                builder,
                LLVMOrcJITTargetMachineBuilderCreateFromTargetMachine(tm),
            );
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

            let mut syms: Vec<(String, usize)> = rt::symbols()
                .into_iter()
                .map(|(n, a)| (n.to_string(), a))
                .collect();
            syms.extend(crate::xlib::symbols());
            let mut pairs: Vec<LLVMOrcCSymbolMapPair> = syms
                .iter()
                .map(|(n, a)| LLVMOrcCSymbolMapPair {
                    Name: LLVMOrcLLJITMangleAndIntern(jit, cstr(n).as_ptr()),
                    Sym: LLVMJITEvaluatedSymbol {
                        Address: *a as u64,
                        Flags: LLVMJITSymbolFlags {
                            GenericFlags:
                                LLVMJITSymbolGenericFlags::LLVMJITSymbolGenericFlagsExported as u8
                                    | LLVMJITSymbolGenericFlags::LLVMJITSymbolGenericFlagsCallable
                                        as u8,
                            TargetFlags: 0,
                        },
                    },
                })
                .collect();
            check_err(LLVMOrcJITDylibDefine(
                jd,
                LLVMOrcAbsoluteSymbols(pairs.as_mut_ptr(), pairs.len()),
            ))
            .map_err(jit_err)?;
            Ok(Jit { jit, jd })
        }
    }

    /// Add one bitcode unit, as cached machine code or as IR. `rt` null: the dylib's default tracker.
    fn add(
        &self,
        art: &Artifact,
        bitcode: &[u8],
        rt: LLVMOrcResourceTrackerRef,
        cache: bool,
        file: &str,
    ) -> Result<bool, Lines> {
        let jit_err = |e: String| vec![diag::line(file, "E0501", &e)];
        unsafe {
            if cache {
                let (obj, cached) = object_for(art, bitcode, file)?;
                let buf = LLVMCreateMemoryBufferWithMemoryRangeCopy(
                    obj.as_ptr().cast(),
                    obj.len(),
                    c"xir-object".as_ptr(),
                );
                let e = if rt.is_null() {
                    LLVMOrcLLJITAddObjectFile(self.jit, self.jd, buf)
                } else {
                    LLVMOrcLLJITAddObjectFileWithRT(self.jit, rt, buf)
                };
                check_err(e).map_err(jit_err)?;
                return Ok(cached);
            }
            let tsc = LLVMOrcCreateNewThreadSafeContext();
            let module =
                driver::load_bitcode(bitcode, LLVMOrcThreadSafeContextGetContext(tsc), file)?;
            let tsm = LLVMOrcCreateNewThreadSafeModule(module, tsc);
            LLVMOrcDisposeThreadSafeContext(tsc);
            let e = if rt.is_null() {
                LLVMOrcLLJITAddLLVMIRModule(self.jit, self.jd, tsm)
            } else {
                LLVMOrcLLJITAddLLVMIRModuleWithRT(self.jit, rt, tsm)
            };
            check_err(e).map_err(jit_err)?;
            Ok(false)
        }
    }

    fn lookup(&self, name: &str) -> Result<usize, String> {
        let mut addr = 0;
        check_err(unsafe { LLVMOrcLLJITLookup(self.jit, &mut addr, cstr(name).as_ptr()) })?;
        Ok(addr as usize)
    }

    /// Slot addresses for module `m` at `generation` (0 for other modules' slots).
    fn slot_addrs(&self, art: &Artifact, m: &str, generation: u32) -> Result<Vec<usize>, String> {
        art.slots
            .iter()
            .map(|(sm, f)| {
                if sm == m {
                    self.lookup(&module_symbol(m, f, generation))
                } else {
                    Ok(0)
                }
            })
            .collect()
    }
}

/// JIT-compile and run `main`. Returns the process exit code.
pub fn run(art: &Artifact, file: &str, opts: RunOpts) -> Result<(i32, RunStats), Lines> {
    let jit_err = |e: String| vec![diag::line(file, "E0501", &e)];
    let t0 = Instant::now();
    let j = Jit::new(art, file)?;
    let mut all_cached = j.add(art, &art.bitcode, std::ptr::null_mut(), opts.cache, file)?;
    let mut mods = Vec::new();
    for m in &art.mods {
        let tracker = unsafe { LLVMOrcJITDylibCreateResourceTracker(j.jd) };
        all_cached &= j.add(art, &m.bitcode, tracker, opts.cache, &m.path)?;
        let slot_addrs = j.slot_addrs(art, &m.name, 0).map_err(jit_err)?;
        let mtime = std::fs::metadata(&m.path).and_then(|md| md.modified()).ok();
        mods.push(ModState {
            name: m.name.clone(),
            path: m.path.clone(),
            mtime,
            gens: vec![Some(Gen {
                slot_addrs,
                refs: 0,
                tracker: tracker as usize,
            })],
        });
    }
    let entry = j
        .lookup(ENTRY_SYMBOL)
        .map_err(|_| vec![diag::line(file, "E0220", "no `main` function")])?;
    let kind = unsafe { *(j.lookup(MAIN_KIND_SYMBOL).map_err(jit_err)? as *const i32) };
    let helper = |n: &str| j.lookup(n).map_err(jit_err);
    let helpers = unsafe {
        Helpers {
            resume: std::mem::transmute::<usize, extern "C" fn(rt::Handle)>(helper(
                "xir_coro_resume",
            )?),
            destroy: std::mem::transmute::<usize, extern "C" fn(rt::Handle)>(helper(
                "xir_coro_destroy",
            )?),
            done: std::mem::transmute::<usize, extern "C" fn(rt::Handle) -> i32>(helper(
                "xir_coro_done",
            )?),
            promise: std::mem::transmute::<usize, extern "C" fn(rt::Handle) -> *mut u8>(helper(
                "xir_coro_promise",
            )?),
        }
    };
    let jit_ns = t0.elapsed().as_nanos() as u64;

    let slot_mod: Vec<usize> = art
        .slots
        .iter()
        .map(|(m, _)| art.mods.iter().position(|b| &b.name == m).unwrap())
        .collect();
    let (jit_ptr, jd) = (j.jit, j.jd);
    let blobs = art.mods.clone();
    let art2 = art.clone();
    let compile: rt::CompileFn = Box::new(move |m, generation| {
        let blob = &blobs[m];
        let bc = driver::rebuild_module(blob, generation, &art2.target, &art2.fs_allow)?;
        let j = Jit { jit: jit_ptr, jd };
        let tracker = unsafe { LLVMOrcJITDylibCreateResourceTracker(jd) };
        j.add(&art2, &bc, tracker, false, &blob.path)
            .map_err(|l| l.join("\n"))?;
        let addrs = j.slot_addrs(&art2, &blob.name, generation)?;
        Ok((addrs, tracker as usize))
    });
    let remove: rt::RemoveFn = Box::new(|tracker| unsafe {
        let tr = tracker as LLVMOrcResourceTrackerRef;
        let _ = check_err(LLVMOrcResourceTrackerRemove(tr));
        LLVMOrcReleaseResourceTracker(tr);
    });
    let cfg = Config {
        seed: opts.seed,
        prof: opts.prof,
        trace: opts.trace,
        fs_allow: art.fs_allow.clone(),
        file: file.to_string(),
    };
    rt::init(cfg, helpers, mods, slot_mod, Some(compile), Some(remove));
    let t1 = Instant::now();
    let mut code = rt::run_main(entry, kind);
    let run_ns = t1.elapsed().as_nanos() as u64;
    if !rt::finish_run() {
        code = 101;
    }
    let stats = RunStats {
        jit: if !opts.cache {
            "ir"
        } else if all_cached {
            "cached"
        } else {
            "cold"
        },
        jit_ns,
        run_ns,
    };
    Ok((code, stats))
}
