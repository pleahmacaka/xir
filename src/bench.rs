//! `xir bench`: stage timings for compiling and running one program, repeated,
//! with a noise warning when the run-to-run spread is high.

use crate::{Args, compile, driver, fail, fail_lines, jit, target::Target};

pub struct Summary {
    pub median: f64,
    pub cv: f64,
}

/// Median and coefficient of variation of samples in nanoseconds.
pub fn summarize(xs: &[u64]) -> Summary {
    let mut v: Vec<f64> = xs.iter().map(|&x| x as f64).collect();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = if v.is_empty() { 0.0 } else { v[v.len() / 2] };
    let mean = v.iter().sum::<f64>() / v.len().max(1) as f64;
    let var = v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / v.len().max(1) as f64;
    let cv = if mean > 0.0 { var.sqrt() / mean } else { 0.0 };
    Summary { median, cv }
}

pub const NOISY_CV: f64 = 0.05;

fn ms(ns: f64) -> String {
    format!("{:.3}", ns / 1e6)
}

pub fn program(a: &Args) -> ! {
    let f = a.file.clone().unwrap_or_else(|| fail(crate::USAGE));
    if !f.ends_with(".xr") {
        fail(crate::diag::line(
            &f,
            "E0404",
            "bench takes a .xr source file",
        ));
    }
    let runs = a.runs.unwrap_or(5).max(1);
    let mut rows: Vec<(String, Vec<u64>)> = ["front", "codegen", "opt", "jit", "run"]
        .iter()
        .map(|s| (s.to_string(), Vec::new()))
        .collect();
    let mut jit_modes = Vec::new();
    let mut code = 0;
    let mut target = String::new();
    // each run happens in a child process: a run owns the process (exit codes, traps, runtime state)
    let exe = std::env::current_exe().unwrap_or_else(|e| fail(e.to_string()));
    for i in 0..runs {
        let mut t = driver::Timings::default();
        let art = compile(a, &f, &mut t, false);
        target = format!(
            "{} {} {}",
            art.target.triple, art.target.cpu, art.target.features
        );
        driver::verify_artifact(&art, &Target::host(), &f).unwrap_or_else(|l| fail_lines(l));
        let tmp = std::env::temp_dir().join(format!("xir-bench-{}-{i}.exb", std::process::id()));
        std::fs::write(&tmp, art.encode()).unwrap_or_else(|e| fail(e.to_string()));
        let out = std::process::Command::new(&exe)
            .arg("__bench-run")
            .arg(&tmp)
            .args(
                a.seed
                    .map(|s| vec!["--test-seed".to_string(), s.to_string()])
                    .unwrap_or_default(),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap_or_else(|e| fail(e.to_string()));
        let _ = std::fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err
            .lines()
            .find(|l| l.starts_with("bench "))
            .unwrap_or_else(|| fail(&err));
        let mut kv = std::collections::HashMap::new();
        for p in line.split_whitespace().skip(1) {
            if let Some((k, v)) = p.split_once('=') {
                kv.insert(k.to_string(), v.to_string());
            }
        }
        code = kv.get("code").and_then(|c| c.parse().ok()).unwrap_or(-1);
        jit_modes.push(kv.get("jit").cloned().unwrap_or_default());
        let get = |k: &str| kv.get(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        rows[0].1.push(t.front);
        rows[1].1.push(t.codegen);
        rows[2].1.push(t.opt);
        rows[3].1.push(get("jit_ns"));
        rows[4].1.push(get("run_ns"));
    }
    println!("target\t{}", target.trim_end());
    println!("stage\tmedian_ms\tcv\truns");
    let mut noisy = Vec::new();
    for (name, xs) in &rows {
        let s = summarize(xs);
        println!("{name}\t{}\t{:.3}\t{}", ms(s.median), s.cv, xs.len());
        if s.cv > NOISY_CV && s.median > 1e5 {
            noisy.push(name.clone());
        }
    }
    println!("jit_mode\t{}", jit_modes.join(","));
    println!("exit_code\t{code}");
    if !noisy.is_empty() {
        eprintln!(
            "warning: noisy measurement (cv > {NOISY_CV}) for {}; close other load or raise --runs",
            noisy.join(", ")
        );
    }
    std::process::exit(0)
}

/// Child side of `xir bench`: run an artifact and report JIT and run time on stderr.
pub fn child(path: &str, seed: Option<u64>) -> ! {
    let art = driver::read_artifact(path).unwrap_or_else(|l| fail_lines(l));
    let opts = jit::RunOpts {
        seed,
        prof: false,
        trace: None,
        cache: true,
    };
    let (code, st) = jit::run(&art, path, opts).unwrap_or_else(|l| fail_lines(l));
    eprintln!(
        "bench code={code} jit={} jit_ns={} run_ns={}",
        st.jit, st.jit_ns, st.run_ns
    );
    std::process::exit(0)
}
