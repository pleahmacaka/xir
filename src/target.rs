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
    TargetErr {
        code,
        msg: msg.into(),
    }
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
    Parts {
        arch,
        os: it.next().unwrap_or(""),
        env: it.next().unwrap_or(""),
    }
}

/// Features the named CPU implies, from clang's tables (scripts/gen-cpus.sh).
pub fn implied(arch: Arch, cpu: &str) -> Option<&'static [&'static str]> {
    let table = match arch {
        Arch::X86_64 => cpus::X86_64_IMPLIED,
        Arch::Aarch64 => cpus::AARCH64_IMPLIED,
    };
    table.iter().find(|(c, _)| *c == cpu).map(|(_, f)| *f)
}

impl Target {
    /// Resolve CLI arguments. `host` resolves to the concrete host triple, CPU and features,
    /// which are recorded as such: the artifact never says "host".
    pub fn resolve(
        target: Option<&str>,
        cpu: Option<&str>,
        features: Option<&str>,
    ) -> Result<Target, TargetErr> {
        let Some(target) = target else {
            return Err(terr("E0304", "no target: pass --target <triple|host>"));
        };
        if target == "host" {
            if cpu.is_some() || features.is_some() {
                return Err(terr(
                    "E0304",
                    "--target host takes no --cpu/--features; they come from the host",
                ));
            }
            return Ok(Target::host());
        }
        let Some(cpu) = cpu else {
            return Err(terr(
                "E0304",
                format!("no CPU for {target}: pass --cpu <name>"),
            ));
        };
        let t = Target {
            triple: llvm::normalize_triple(target),
            cpu: cpu.to_string(),
            features: features.unwrap_or("").to_string(),
        };
        t.validate()?;
        Ok(t)
    }

    pub fn host() -> Target {
        Target {
            triple: llvm::host_triple(),
            cpu: llvm::host_cpu(),
            features: llvm::host_features(),
        }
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
            a => {
                return Err(terr(
                    "E0301",
                    format!("unsupported architecture `{a}` in `{}`", self.triple),
                ));
            }
        };
        if p.os != "linux" {
            return Err(terr(
                "E0301",
                format!(
                    "unsupported OS `{}` in `{}` (Linux only)",
                    p.os, self.triple
                ),
            ));
        }
        let (cpus, feats) = match arch {
            Arch::X86_64 => (cpus::X86_64_CPUS, cpus::X86_64_FEATURES),
            Arch::Aarch64 => (cpus::AARCH64_CPUS, cpus::AARCH64_FEATURES),
        };
        if !cpus.contains(&self.cpu.as_str()) {
            return Err(terr(
                "E0302",
                format!("unknown CPU `{}` for {}", self.cpu, p.arch),
            ));
        }
        for f in self.features.split(',').filter(|f| !f.is_empty()) {
            let name = f.strip_prefix('+').or_else(|| f.strip_prefix('-'));
            match name {
                None => {
                    return Err(terr(
                        "E0305",
                        format!("feature `{f}` must start with + or -"),
                    ));
                }
                Some(n) if !feats.contains(&n) => {
                    return Err(terr(
                        "E0305",
                        format!("unknown feature `{n}` for {}", p.arch),
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Every feature this target can use: implied by the CPU, plus `+f`, minus `-f`.
    pub fn effective(&self) -> Vec<String> {
        let mut set: Vec<String> = implied(self.arch(), &self.cpu)
            .unwrap_or(&[])
            .iter()
            .map(|s| s.to_string())
            .collect();
        for f in self.features.split(',').filter(|f| !f.is_empty()) {
            if let Some(n) = f.strip_prefix('+') {
                if !set.iter().any(|x| x == n) {
                    set.push(n.to_string());
                }
            } else if let Some(n) = f.strip_prefix('-') {
                set.retain(|x| x != n);
            }
        }
        set
    }

    pub fn has(&self, feature: &str) -> bool {
        self.effective().iter().any(|f| f == feature)
    }

    /// Can an artifact built for `self` run on `dest`?
    /// Every feature the artifact may use must be available on the destination.
    pub fn check_runs_on(&self, dest: &Target) -> Result<(), String> {
        let (a, d) = (parts(&self.triple), parts(&dest.triple));
        if (a.arch, a.os, a.env) != (d.arch, d.os, d.env) {
            return Err(format!(
                "artifact triple {} does not match destination {}",
                self.triple, dest.triple
            ));
        }
        if self.cpu != dest.cpu && implied(self.arch(), &self.cpu).is_none() {
            return Err(format!(
                "artifact cpu {} does not match destination cpu {}",
                self.cpu, dest.cpu
            ));
        }
        let have = dest.effective();
        let missing: Vec<String> = self
            .effective()
            .into_iter()
            .filter(|f| !have.contains(f))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "artifact needs features the destination lacks: {}",
                missing.join(",")
            ));
        }
        Ok(())
    }
}
