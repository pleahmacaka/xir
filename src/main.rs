//! xir: compiler and runner for the Xir language.

mod artifact;
mod ast;
mod bench;
mod check;
mod codegen;
mod cpus;
mod diag;
mod driver;
mod jit;
mod lex;
mod libtool;
mod llvm;
mod parse;
mod perf;
mod regions;
mod rt;
mod sandbox;
mod target;
mod xlib;

use artifact::Artifact;
use target::Target;

const USAGE: &str = "\
usage:
  xir check <file.xr>
  xir build <file.xr> --target <triple|host> [--cpu <name>] [--features <+a,-b>] [--fs-allow <abs path>]... [-o <out.exb>]
  xir verify <file.exb> [--target <triple|host> --cpu <name> --features <list>]   (default destination: host)
  xir run <file.exb> [--test-seed <n>] [--no-cache]
  xir run <file.xr> --target <triple|host> [--cpu ..] [--features ..] [--fs-allow ..] [--test-seed <n>] [--no-cache]
  xir prof <file.exb|file.xr> [build flags] [--test-seed <n>] [--trace <out.json>]
  xir bench <file.xr> --target <triple|host> [build flags] [--runs <n>]
  xir ir <file.exb>
  xir lib list
  xir lib fuzz [--iters <n>] [--seed <n>]
  xir lib bench [--record] [--gate] [--quick]
  xir --explain <CODE>";

#[derive(Default)]
pub struct Args {
    cmd: String,
    sub: Option<String>,
    file: Option<String>,
    target: Option<String>,
    cpu: Option<String>,
    features: Option<String>,
    fs_allow: Vec<String>,
    out: Option<String>,
    seed: Option<u64>,
    trace: Option<String>,
    no_cache: bool,
    runs: Option<usize>,
    iters: Option<u64>,
    record: bool,
    gate: bool,
    quick: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let mut a = Args {
        cmd: it.next().ok_or(USAGE)?,
        ..Default::default()
    };
    if a.cmd == "--explain" {
        a.file = Some(it.next().ok_or(USAGE)?);
        return Ok(a);
    }
    if a.cmd == "lib" {
        a.sub = Some(it.next().ok_or(USAGE)?);
    }
    while let Some(x) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        let num = |name: &str, v: String| {
            v.parse::<u64>()
                .map_err(|_| format!("{name} needs a number"))
        };
        match x.as_str() {
            "--target" => a.target = Some(val("--target")?),
            "--cpu" => a.cpu = Some(val("--cpu")?),
            "--features" => a.features = Some(val("--features")?),
            "--fs-allow" => a.fs_allow.push(val("--fs-allow")?),
            "-o" => a.out = Some(val("-o")?),
            "--test-seed" | "--seed" => a.seed = Some(num(&x, val(&x)?)?),
            "--trace" => a.trace = Some(val("--trace")?),
            "--runs" => a.runs = Some(num("--runs", val("--runs")?)? as usize),
            "--iters" => a.iters = Some(num("--iters", val("--iters")?)?),
            "--no-cache" => a.no_cache = true,
            "--record" => a.record = true,
            "--gate" => a.gate = true,
            "--quick" => a.quick = true,
            f if !f.starts_with('-') && a.file.is_none() => a.file = Some(f.to_string()),
            f => return Err(format!("unknown argument `{f}`\n{USAGE}")),
        }
    }
    Ok(a)
}

/// Print diagnostics and exit 1.
pub fn fail(lines: impl AsRef<str>) -> ! {
    let s = lines.as_ref();
    eprint!("{s}");
    if !s.ends_with('\n') {
        eprintln!();
    }
    std::process::exit(1)
}

pub fn fail_lines(lines: Vec<String>) -> ! {
    fail(lines.join("\n"))
}

fn resolve_target(a: &Args, file: &str) -> Target {
    Target::resolve(a.target.as_deref(), a.cpu.as_deref(), a.features.as_deref())
        .unwrap_or_else(|e| fail(diag::line(file, e.code, &e.msg)))
}

pub fn compile(a: &Args, file: &str, t: &mut driver::Timings, use_cache: bool) -> Artifact {
    let src = std::fs::read_to_string(file)
        .unwrap_or_else(|e| fail(diag::line(file, "E0404", &e.to_string())));
    let target = resolve_target(a, file);
    for p in &a.fs_allow {
        if !p.starts_with('/') {
            fail(diag::line(
                file,
                "E0306",
                &format!("fs allow-list entry `{p}` is not absolute"),
            ));
        }
    }
    let t0 = std::time::Instant::now();
    let p = driver::frontend(&src, file).unwrap_or_else(|d| fail(d));
    t.front += t0.elapsed().as_nanos() as u64;
    // build cache for the edit loop: unchanged sources skip codegen and O3
    let key = build_key(&src, &p, &target, &a.fs_allow);
    let cached = cache_path(&key);
    if use_cache
        && let Ok(bytes) = std::fs::read(&cached)
        && let Ok(art) = Artifact::decode(&bytes)
        && art.source == file
    {
        return art;
    }
    let art = driver::build(&p, &target, &a.fs_allow, file, t).unwrap_or_else(|l| fail_lines(l));
    if use_cache {
        let _ = std::fs::create_dir_all(jit::cache_dir());
        let tmp = cached.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::write(&tmp, art.encode()).is_ok() {
            let _ = std::fs::rename(&tmp, &cached);
        }
    }
    art
}

fn build_key(src: &str, p: &driver::Program, target: &Target, fs_allow: &[String]) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"build\0");
    h.update(env!("CARGO_PKG_VERSION").as_bytes());
    // the compiler itself is part of the key: a rebuilt xir never reuses old artifacts
    if let Some(md) = std::env::current_exe()
        .ok()
        .and_then(|e| std::fs::metadata(e).ok())
    {
        h.update(&md.len().to_le_bytes());
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .unwrap_or_default();
        h.update(&mtime.as_nanos().to_le_bytes());
    }
    for s in [&target.triple, &target.cpu, &target.features] {
        h.update(s.as_bytes());
        h.update(&[0]);
    }
    for f in fs_allow {
        h.update(f.as_bytes());
        h.update(&[0]);
    }
    h.update(src.as_bytes());
    for m in &p.mods {
        h.update(m.path.as_bytes());
        h.update(&[0]);
        h.update(&std::fs::read(&m.path).unwrap_or_default());
    }
    h.finalize().to_hex().to_string()
}

fn cache_path(key: &str) -> std::path::PathBuf {
    jit::cache_dir().join(format!("{key}.exb"))
}

fn load(a: &Args, f: &str) -> Artifact {
    if f.ends_with(".xr") {
        compile(a, f, &mut driver::Timings::default(), !a.no_cache)
    } else {
        driver::read_artifact(f).unwrap_or_else(|l| fail_lines(l))
    }
}

fn run(a: &Args, prof: bool) -> ! {
    let f = a.file.clone().unwrap_or_else(|| fail(USAGE));
    let art = load(a, &f);
    // same gate as on a destination device: verifier + target match against this host
    driver::verify_artifact(&art, &Target::host(), &f).unwrap_or_else(|l| fail_lines(l));
    let opts = jit::RunOpts {
        seed: a.seed,
        prof: prof || a.trace.is_some(),
        trace: a.trace.clone(),
        cache: !a.no_cache,
    };
    let (code, _) = jit::run(&art, &f, opts).unwrap_or_else(|l| fail_lines(l));
    std::process::exit(code);
}

fn main() {
    let a = parse_args().unwrap_or_else(|e| fail(e));
    let file = || a.file.clone().unwrap_or_else(|| fail(USAGE));
    match a.cmd.as_str() {
        "--explain" => {
            let code = file();
            match diag::explain(&code) {
                Some(t) => println!("{code} {t}"),
                None => fail(format!("unknown code `{code}`")),
            }
        }
        "check" => {
            let f = file();
            let src = std::fs::read_to_string(&f)
                .unwrap_or_else(|e| fail(diag::line(&f, "E0404", &e.to_string())));
            driver::frontend(&src, &f).unwrap_or_else(|d| fail(d));
            println!("ok {f}");
        }
        "build" => {
            let f = file();
            let art = compile(&a, &f, &mut driver::Timings::default(), false);
            let out = a.out.clone().unwrap_or_else(|| {
                std::path::Path::new(&f)
                    .with_extension("exb")
                    .to_string_lossy()
                    .into_owned()
            });
            std::fs::write(&out, art.encode())
                .unwrap_or_else(|e| fail(diag::line(&out, "E0404", &e.to_string())));
            let total: usize =
                art.bitcode.len() + art.mods.iter().map(|m| m.bitcode.len()).sum::<usize>();
            println!(
                "built {out} triple={} cpu={} modules={} bitcode={total}",
                art.target.triple,
                art.target.cpu,
                art.mods.len()
            );
        }
        "verify" => {
            let f = file();
            let art = driver::read_artifact(&f).unwrap_or_else(|l| fail_lines(l));
            let dest = if a.target.is_some() {
                resolve_target(&a, &f)
            } else {
                Target::host()
            };
            driver::verify_artifact(&art, &dest, &f).unwrap_or_else(|l| fail_lines(l));
            println!(
                "ok {f} verifier=pass target={} cpu={}",
                dest.triple, dest.cpu
            );
        }
        "ir" => {
            let f = file();
            let art = driver::read_artifact(&f).unwrap_or_else(|l| fail_lines(l));
            print!(
                "{}",
                driver::ir_text(&art, &f).unwrap_or_else(|l| fail_lines(l))
            );
        }
        "run" => run(&a, false),
        "prof" => run(&a, true),
        "bench" => bench::program(&a),
        "lib" => libtool::main(&a),
        "__bench-run" => bench::child(&file(), a.seed),
        _ => fail(USAGE),
    }
}
