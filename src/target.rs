//! Target pinning. Every build names triple + CPU (+ optional features).
//! No multiversioning, no runtime dispatch: the artifact runs only where it matches.

use crate::cpus;
use crate::llvm;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub triple: String,
    pub cpu: String,
    /// Comma separated `+feat`/`-feat`, LLVM syntax. May be empty.
    pub features: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Aarch64,
}

pub struct TargetErr {
    pub code: &'static str,
    pub msg: String,
}

fn terr(code: &'static str, msg: impl Into<String>) -> TargetErr {
    TargetErr { code, msg: msg.into() }
}

struct Parts<'a> {
    arch: &'a str,
    os: &'a str,
    env: &'a str,
}

fn parts(triple: &str) -> Parts<'_> {
    let mut it = triple.split('-');
    let arch = it.next().unwrap_or("");
    let _vendor = it.next();
    Parts { arch, os: it.next().unwrap_or(""), env: it.next().unwrap_or("") }
}

/// Features that a baseline CPU level requires on the destination.
fn baseline_requires(arch: Arch, cpu: &str) -> Option<&'static [&'static str]> {
    const V2: &[&str] = &["cx16", "sahf", "popcnt", "sse3", "sse4.1", "sse4.2", "ssse3"];
    const V3: &[&str] = &[
        "cx16", "sahf", "popcnt", "sse3", "sse4.1", "sse4.2", "ssse3",
        "avx", "avx2", "bmi", "bmi2", "f16c", "fma", "lzcnt", "movbe", "xsave",
    ];
    const V4: &[&str] = &[
        "cx16", "sahf", "popcnt", "sse3", "sse4.1", "sse4.2", "ssse3",
        "avx", "avx2", "bmi", "bmi2", "f16c", "fma", "lzcnt", "movbe", "xsave",
        "avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl",
    ];
    match (arch, cpu) {
        (Arch::X86_64, "x86-64" | "generic") => Some(&[]),
        (Arch::X86_64, "x86-64-v2") => Some(V2),
        (Arch::X86_64, "x86-64-v3") => Some(V3),
        (Arch::X86_64, "x86-64-v4") => Some(V4),
        (Arch::Aarch64, "generic") => Some(&[]),
        _ => None,
    }
}

impl Target {
    /// Resolve CLI arguments. `host` resolves to the concrete host triple, CPU and features,
    /// which are recorded as such: the artifact never says "host".
    pub fn resolve(target: Option<&str>, cpu: Option<&str>, features: Option<&str>) -> Result<Target, TargetErr> {
        let Some(target) = target else {
            return Err(terr("E0304", "no target: pass --target <triple|host>"));
        };
        if target == "host" {
            if cpu.is_some() || features.is_some() {
                return Err(terr("E0304", "--target host takes no --cpu/--features; they come from the host"));
            }
            return Ok(Target::host());
        }
        let Some(cpu) = cpu else {
            return Err(terr("E0304", format!("no CPU for {target}: pass --cpu <name>")));
        };
        let t = Target { triple: llvm::normalize_triple(target), cpu: cpu.to_string(), features: features.unwrap_or("").to_string() };
        t.validate()?;
        Ok(t)
    }

    pub fn host() -> Target {
        Target { triple: llvm::host_triple(), cpu: llvm::host_cpu(), features: llvm::host_features() }
    }

    pub fn arch(&self) -> Arch {
        match parts(&self.triple).arch {
            "aarch64" | "arm64" => Arch::Aarch64,
            _ => Arch::X86_64,
        }
    }

    pub fn validate(&self) -> Result<(), TargetErr> {
        let p = parts(&self.triple);
        let arch = match p.arch {
            "x86_64" => Arch::X86_64,
            "aarch64" => Arch::Aarch64,
            a => return Err(terr("E0301", format!("unsupported architecture `{a}` in `{}`", self.triple))),
        };
        if p.os != "linux" {
            return Err(terr("E0301", format!("unsupported OS `{}` in `{}` (Linux only)", p.os, self.triple)));
        }
        let (cpus, feats) = match arch {
            Arch::X86_64 => (cpus::X86_64_CPUS, cpus::X86_64_FEATURES),
            Arch::Aarch64 => (cpus::AARCH64_CPUS, cpus::AARCH64_FEATURES),
        };
        if !cpus.contains(&self.cpu.as_str()) {
            return Err(terr("E0302", format!("unknown CPU `{}` for {}", self.cpu, p.arch)));
        }
        for f in self.features.split(',').filter(|f| !f.is_empty()) {
            let name = f.strip_prefix('+').or_else(|| f.strip_prefix('-'));
            match name {
                None => return Err(terr("E0305", format!("feature `{f}` must start with + or -"))),
                Some(n) if !feats.contains(&n) => {
                    return Err(terr("E0305", format!("unknown feature `{n}` for {}", p.arch)));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn enabled(&self) -> impl Iterator<Item = &str> {
        self.features.split(',').filter_map(|f| f.strip_prefix('+'))
    }

    /// Can an artifact built for `self` run on `dest`?
    pub fn check_runs_on(&self, dest: &Target) -> Result<(), String> {
        let (a, d) = (parts(&self.triple), parts(&dest.triple));
        if (a.arch, a.os, a.env) != (d.arch, d.os, d.env) {
            return Err(format!("artifact triple {} does not match destination {}", self.triple, dest.triple));
        }
        let dest_has = |f: &str| dest.enabled().any(|x| x == f);
        if self.cpu != dest.cpu {
            match baseline_requires(self.arch(), &self.cpu) {
                Some(req) => {
                    let missing: Vec<&str> = req.iter().copied().filter(|f| !dest_has(f)).collect();
                    if !missing.is_empty() {
                        return Err(format!(
                            "artifact cpu {} needs features the destination lacks: {}",
                            self.cpu,
                            missing.join(",")
                        ));
                    }
                }
                None => {
                    return Err(format!("artifact cpu {} does not match destination cpu {}", self.cpu, dest.cpu));
                }
            }
        }
        let missing: Vec<&str> = self.enabled().filter(|f| !dest_has(f)).collect();
        if !missing.is_empty() {
            return Err(format!("artifact needs features the destination lacks: {}", missing.join(",")));
        }
        Ok(())
    }
}
