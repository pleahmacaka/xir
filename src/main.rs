//! xir: compiler and runner for the Xir language.

mod artifact;
mod ast;
mod check;
mod codegen;
mod cpus;
mod diag;
mod driver;
mod jit;
mod lex;
mod llvm;
mod parse;
mod target;

use artifact::Artifact;
use target::Target;

const USAGE: &str = "\
usage:
  xir check <file.xr>
  xir build <file.xr> --target <triple|host> [--cpu <name>] [--features <+a,-b>] [--fs-allow <abs path>]... [-o <out.exb>]
  xir verify <file.exb> [--target <triple|host> --cpu <name> --features <list>]   (default destination: host)
  xir run <file.exb>
  xir run <file.xr> --target <triple|host> [--cpu <name>] [--features <list>]
  xir ir <file.exb>
  xir --explain <CODE>";

#[derive(Default)]
struct Args {
    cmd: String,
    file: Option<String>,
    target: Option<String>,
    cpu: Option<String>,
    features: Option<String>,
    fs_allow: Vec<String>,
    out: Option<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let mut a = Args { cmd: it.next().ok_or(USAGE)?, ..Default::default() };
    if a.cmd == "--explain" {
        a.file = Some(it.next().ok_or(USAGE)?);
        return Ok(a);
    }
    while let Some(x) = it.next() {
        let mut val = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match x.as_str() {
            "--target" => a.target = Some(val("--target")?),
            "--cpu" => a.cpu = Some(val("--cpu")?),
            "--features" => a.features = Some(val("--features")?),
            "--fs-allow" => a.fs_allow.push(val("--fs-allow")?),
            "-o" => a.out = Some(val("-o")?),
            f if !f.starts_with('-') && a.file.is_none() => a.file = Some(f.to_string()),
            f => return Err(format!("unknown argument `{f}`\n{USAGE}")),
        }
    }
    Ok(a)
}

/// Print diagnostics and exit 1.
fn fail(lines: impl AsRef<str>) -> ! {
    let s = lines.as_ref();
    eprint!("{s}");
    if !s.ends_with('\n') {
        eprintln!();
    }
    std::process::exit(1)
}

fn fail_lines(lines: Vec<String>) -> ! {
    fail(lines.join("\n"))
}

fn resolve_target(a: &Args, file: &str) -> Target {
    Target::resolve(a.target.as_deref(), a.cpu.as_deref(), a.features.as_deref())
        .unwrap_or_else(|e| fail(diag::line(file, e.code, &e.msg)))
}

fn compile(a: &Args, file: &str) -> Artifact {
    let src = std::fs::read_to_string(file).unwrap_or_else(|e| fail(diag::line(file, "E0404", &e.to_string())));
    let target = resolve_target(a, file);
    for p in &a.fs_allow {
        if !p.starts_with('/') {
            fail(diag::line(file, "E0306", &format!("fs allow-list entry `{p}` is not absolute")));
        }
    }
    let m = driver::frontend(&src, file).unwrap_or_else(|d| fail(d));
    driver::build(&m, &target, &a.fs_allow, file).unwrap_or_else(|l| fail_lines(l))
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
            let src = std::fs::read_to_string(&f).unwrap_or_else(|e| fail(diag::line(&f, "E0404", &e.to_string())));
            driver::frontend(&src, &f).unwrap_or_else(|d| fail(d));
            println!("ok {f}");
        }
        "build" => {
            let f = file();
            let art = compile(&a, &f);
            let out = a.out.clone().unwrap_or_else(|| {
                std::path::Path::new(&f).with_extension("exb").to_string_lossy().into_owned()
            });
            std::fs::write(&out, art.encode()).unwrap_or_else(|e| fail(diag::line(&out, "E0404", &e.to_string())));
            println!("built {out} triple={} cpu={} bitcode={}", art.target.triple, art.target.cpu, art.bitcode.len());
        }
        "verify" => {
            let f = file();
            let art = driver::read_artifact(&f).unwrap_or_else(|l| fail_lines(l));
            let dest = if a.target.is_some() { resolve_target(&a, &f) } else { Target::host() };
            driver::verify_artifact(&art, &dest, &f).unwrap_or_else(|l| fail_lines(l));
            println!("ok {f} verifier=pass target={} cpu={}", dest.triple, dest.cpu);
        }
        "ir" => {
            let f = file();
            let art = driver::read_artifact(&f).unwrap_or_else(|l| fail_lines(l));
            print!("{}", driver::ir_text(&art, &f).unwrap_or_else(|l| fail_lines(l)));
        }
        "run" => {
            let f = file();
            let art = if f.ends_with(".xr") { compile(&a, &f) } else { driver::read_artifact(&f).unwrap_or_else(|l| fail_lines(l)) };
            // same gate as on a destination device: verifier + target match against this host
            driver::verify_artifact(&art, &Target::host(), &f).unwrap_or_else(|l| fail_lines(l));
            let code = jit::run(&art, &f).unwrap_or_else(|l| fail_lines(l));
            std::process::exit(code);
        }
        _ => fail(USAGE),
    }
}
