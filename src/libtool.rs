//! `xir lib`: the library's contract tooling.
//! - list: functions, variants, oracles.
//! - fuzz: differential testing of every variant against the oracle.
//! - bench: per-target performance record (`perf/<triple>.<cpu>.tsv`) and a
//!   regression gate (fails on an oracle mismatch or a slowdown over 15%).

use crate::bench::summarize;
use crate::target::Target;
use crate::xlib::{self, Variant, oracle};
use crate::{Args, fail};
use std::hint::black_box;
use std::time::Instant;

pub const GATE_SLOWDOWN: f64 = 0.15;

pub fn main(a: &Args) {
    match a.sub.as_deref() {
        Some("list") => list(),
        Some("fuzz") => {
            let iters = a.iters.unwrap_or(2000);
            let seed = a.seed.unwrap_or(1);
            match fuzz(iters, seed) {
                Ok(n) => println!(
                    "ok fuzz cases={n} variants={} seed={seed}",
                    names().join(",")
                ),
                Err(e) => fail(e),
            }
        }
        Some("bench") => bench(a),
        _ => fail(crate::USAGE),
    }
}

fn names() -> Vec<&'static str> {
    xlib::variants().iter().map(|v| v.name).collect()
}

/// Variants this host can execute.
fn runnable() -> Vec<Variant> {
    let host = Target::host();
    xlib::variants()
        .into_iter()
        .filter(|v| v.needs.is_empty() || host.has(v.needs))
        .collect()
}

fn list() {
    println!("function\tsignature\tvariants\toracle");
    for (f, sig, o) in xlib::FUNCS {
        println!("{f}\t{sig}\t{}\t{o}", names().join(","));
    }
}

// ---------- fuzzing ----------

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
    /// Lengths biased to small values and to boundaries of 16/32/64-wide kernels.
    pub fn len(&mut self, max: u64) -> usize {
        match self.below(4) {
            0 => self.below(8) as usize,
            1 => {
                let edges = [
                    15u64, 16, 17, 31, 32, 33, 63, 64, 65, 127, 128, 129, 255, 256, 257,
                ];
                edges[self.below(edges.len() as u64) as usize].min(max) as usize
            }
            _ => self.below(max + 1) as usize,
        }
    }
}

fn gen_i64(r: &mut Rng, n: usize) -> Vec<i64> {
    let mode = r.below(5);
    (0..n)
        .map(|_| match mode {
            0 => r.next() as i64,
            1 => r.below(10) as i64 - 5,
            2 => [i64::MIN, i64::MAX, 0, -1, 1][r.below(5) as usize],
            3 => (r.next() as i64) >> r.below(64),
            _ => 42,
        })
        .collect()
}

fn gen_bytes(r: &mut Rng, n: usize, alphabet: u64) -> Vec<u8> {
    (0..n)
        .map(|_| (r.below(alphabet) as u8).wrapping_add(b'a'))
        .collect()
}

fn mismatch(f: &str, v: &str, input: String, want: String, got: String) -> String {
    format!("FUZZ {f} variant={v} differs from oracle: input {input} want {want} got {got}")
}

fn short<T: std::fmt::Debug>(x: &[T]) -> String {
    if x.len() <= 24 {
        format!("{x:?}")
    } else {
        format!("{:?}.. (len {})", &x[..24], x.len())
    }
}

/// Run `iters` random cases per function per variant. Returns the number of cases.
pub fn fuzz(iters: u64, seed: u64) -> Result<u64, String> {
    let vs = runnable();
    let mut r = Rng::new(seed);
    let mut cases = 0;
    for _ in 0..iters {
        // sort
        let x = {
            let n = r.len(700);
            gen_i64(&mut r, n)
        };
        let mut want = x.clone();
        if x.len() <= 300 {
            oracle::sort(&mut want);
        } else {
            want.sort(); // oracle is quadratic; std stable sort agrees with it on i64
        }
        for v in &vs {
            let mut got = x.clone();
            xlib::call_sort(v, &mut got);
            if got != want {
                return Err(mismatch(
                    "sort",
                    v.name,
                    short(&x),
                    short(&want),
                    short(&got),
                ));
            }
        }
        // sum
        let x = {
            let n = r.len(300);
            gen_i64(&mut r, n)
        };
        let want = oracle::sum(&x);
        for v in &vs {
            let got = xlib::call_sum(v, &x);
            if got != want {
                return Err(mismatch(
                    "sum",
                    v.name,
                    short(&x),
                    format!("{want:?}"),
                    format!("{got:?}"),
                ));
            }
        }
        // count
        let x = {
            let n = r.len(2000);
            let al = 1 + r.below(4);
            gen_bytes(&mut r, n, al)
        };
        let b = b'a' + r.below(4) as u8;
        let want = oracle::count(&x, b);
        for v in &vs {
            let got = xlib::call_count(v, &x, b);
            if got != want {
                return Err(mismatch(
                    "count",
                    v.name,
                    short(&x),
                    want.to_string(),
                    got.to_string(),
                ));
            }
        }
        // find: small alphabets make near-misses and periodic needles common
        let alpha = 1 + r.below(3);
        let h = {
            let n = r.len(600);
            gen_bytes(&mut r, n, alpha)
        };
        let nd = if !h.is_empty() && r.below(2) == 0 {
            let s = r.below(h.len() as u64) as usize;
            let l = r.below((h.len() - s) as u64 + 1).min(70) as usize;
            h[s..s + l].to_vec()
        } else {
            {
                let n = r.len(70);
                gen_bytes(&mut r, n, alpha)
            }
        };
        let want = oracle::find(&h, &nd);
        for v in &vs {
            let got = xlib::call_find(v, &h, &nd);
            if got != want {
                return Err(mismatch(
                    "find",
                    v.name,
                    format!("hay={} needle={}", short(&h), short(&nd)),
                    want.to_string(),
                    got.to_string(),
                ));
            }
        }
        // edit_distance, across the 64-bit block boundary
        let alpha = 2 + r.below(4);
        let a = {
            let n = r.len(200);
            gen_bytes(&mut r, n, alpha)
        };
        let b = if r.below(2) == 0 {
            let mut b = a.clone();
            for _ in 0..r.below(8) {
                if b.is_empty() {
                    break;
                }
                let i = r.below(b.len() as u64) as usize;
                match r.below(3) {
                    0 => b[i] = b'a' + r.below(alpha) as u8,
                    1 => {
                        b.remove(i);
                    }
                    _ => b.insert(i, b'a' + r.below(alpha) as u8),
                }
            }
            b
        } else {
            {
                let n = r.len(200);
                gen_bytes(&mut r, n, alpha)
            }
        };
        let want = oracle::edit_distance(&a, &b);
        for v in &vs {
            let got = xlib::call_edit(v, &a, &b);
            if got != want {
                return Err(mismatch(
                    "edit_distance",
                    v.name,
                    format!("a={} b={}", short(&a), short(&b)),
                    want.to_string(),
                    got.to_string(),
                ));
            }
        }
        cases += 5;
    }
    Ok(cases)
}

// ---------- benchmarks ----------

struct Case {
    func: &'static str,
    size: usize,
}

fn cases(quick: bool) -> Vec<Case> {
    let s = |func, size| Case { func, size };
    let k = if quick { 16 } else { 1 };
    vec![
        s("sort", 1_000_000 / k),
        s("sum", 4_000_000 / k),
        s("count", 16_000_000 / k),
        s("find", 16_000_000 / k),
        s("edit_distance", 4_000 / k.min(4)),
    ]
}

/// Timing of `f`: (median ns, coefficient of variation, minimum ns).
/// The gate compares minimums: on a shared machine they are the stablest estimate.
fn time(mut f: impl FnMut(), reps: usize) -> (f64, f64, f64) {
    f();
    let mut xs = Vec::new();
    for _ in 0..reps {
        let t0 = Instant::now();
        f();
        xs.push(t0.elapsed().as_nanos() as u64);
    }
    let s = summarize(&xs);
    (s.median, s.cv, *xs.iter().min().unwrap() as f64)
}

/// Measure one function for one variant; the baseline is the naive or std implementation.
fn measure(c: &Case, v: Option<&Variant>, reps: usize) -> Result<(f64, f64, f64), String> {
    let mut r = Rng::new(7);
    let n = c.size;
    match c.func {
        "sort" => {
            let x: Vec<i64> = (0..n).map(|_| r.next() as i64).collect();
            let mut want = x.clone();
            want.sort_unstable();
            let mut buf = x.clone();
            let res = time(
                || {
                    buf.copy_from_slice(&x);
                    match v {
                        Some(v) => xlib::call_sort(v, &mut buf),
                        None => buf.sort_unstable(),
                    }
                },
                reps,
            );
            if buf != want {
                return Err("sort result differs from reference".into());
            }
            Ok(res)
        }
        "sum" => {
            let x: Vec<i64> = (0..n).map(|_| (r.next() as i64) >> 24).collect();
            let want = oracle::sum(&x);
            assert!(want.is_some(), "bench input must not overflow");
            let mut got = None;
            let res = time(
                || {
                    got = match v {
                        Some(v) => xlib::call_sum(v, black_box(&x)),
                        None => black_box(&x)
                            .iter()
                            .try_fold(0i64, |a, &b| a.checked_add(b)),
                    }
                },
                reps,
            );
            if got != want {
                return Err("sum result differs from oracle".into());
            }
            Ok(res)
        }
        "count" => {
            let x: Vec<u8> = (0..n).map(|_| r.below(256) as u8).collect();
            let want = oracle::count(&x, 7);
            let mut got = 0;
            let res = time(
                || {
                    got = match v {
                        Some(v) => xlib::call_count(v, black_box(&x), 7),
                        None => oracle::count(black_box(&x), 7),
                    }
                },
                reps,
            );
            if got != want {
                return Err("count result differs from oracle".into());
            }
            Ok(res)
        }
        "find" => {
            // English-like text with the needle at the very end
            let words: [&[u8]; 6] = [b"the ", b"quick ", b"brown ", b"fox ", b"jumps ", b"over "];
            let mut h = Vec::with_capacity(n);
            while h.len() < n {
                h.extend_from_slice(words[r.below(6) as usize]);
            }
            h.truncate(n);
            let needle = b"lazy dog jumps quickly";
            h.extend_from_slice(needle);
            let want = (h.len() - needle.len()) as i64;
            let mut got = 0;
            let res = time(
                || {
                    got = match v {
                        Some(v) => xlib::call_find(v, black_box(&h), needle),
                        None => h
                            .windows(needle.len())
                            .position(|w| w == needle)
                            .map(|p| p as i64)
                            .unwrap_or(-1),
                    }
                },
                reps,
            );
            if got != want {
                return Err("find result differs from reference".into());
            }
            Ok(res)
        }
        "edit_distance" => {
            let a: Vec<u8> = (0..n).map(|_| b'a' + r.below(4) as u8).collect();
            let mut b = a.clone();
            for _ in 0..n / 10 {
                let i = r.below(b.len() as u64) as usize;
                b[i] = b'a' + r.below(4) as u8;
            }
            let want = oracle::edit_distance(&a, &b);
            let mut got = 0;
            let res = time(
                || {
                    got = match v {
                        Some(v) => xlib::call_edit(v, black_box(&a), black_box(&b)),
                        None => oracle::edit_distance(black_box(&a), black_box(&b)),
                    }
                },
                reps,
            );
            if got != want {
                return Err("edit_distance result differs from oracle".into());
            }
            Ok(res)
        }
        _ => unreachable!(),
    }
}

pub fn record_path(t: &Target) -> std::path::PathBuf {
    let dir = std::env::var_os("XIR_PERF_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| "perf".into());
    dir.join(format!("{}.{}.tsv", t.triple, t.cpu))
}

fn bench(a: &Args) {
    let host = Target::host();
    let reps = if a.quick { 5 } else { 11 };
    if let Err(e) = fuzz(if a.quick { 200 } else { 1000 }, 1) {
        fail(e);
    }
    let mut rows = Vec::new();
    println!("function\tvariant\tsize\tmedian_ns\tmin_ns\tcv\tbaseline_ns\tspeedup");
    let mut noisy = false;
    for c in cases(a.quick)
        .into_iter()
        .filter(|c| a.file.as_deref().is_none_or(|f| f == c.func))
    {
        let (base, _, _) = measure(&c, None, reps).unwrap_or_else(|e| fail(e));
        for v in runnable() {
            let (ns, cv, min) = measure(&c, Some(&v), reps)
                .unwrap_or_else(|e| fail(format!("{} {}: {e}", c.func, v.name)));
            noisy |= cv > crate::bench::NOISY_CV;
            println!(
                "{}\t{}\t{}\t{:.0}\t{:.0}\t{:.3}\t{:.0}\t{:.2}",
                c.func,
                v.name,
                c.size,
                ns,
                min,
                cv,
                base,
                base / ns
            );
            rows.push((c.func, v.name, c.size, min, ns, base));
        }
    }
    if noisy {
        eprintln!(
            "warning: noisy measurement (cv > {}); results are less reliable",
            crate::bench::NOISY_CV
        );
    }
    let path = record_path(&host);
    if a.gate {
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| fail(format!("{} E0404 no perf record: {e}", path.display())));
        let mut bad = Vec::new();
        for line in text.lines().skip(1) {
            let p: Vec<&str> = line.split('\t').collect();
            if p.len() < 4 {
                continue;
            }
            let (Ok(size), Ok(rec)) = (p[2].parse::<usize>(), p[3].parse::<f64>()) else {
                continue;
            };
            let Some(&(func, vname, _, first, _, _)) = rows
                .iter()
                .find(|r| r.0 == p[0] && r.1 == p[1] && r.2 == size)
            else {
                continue;
            };
            let mut ns = first;
            // a slow sample may be noise: re-measure up to four times and keep the best minimum
            for _ in 0..4 {
                if ns <= rec * (1.0 + GATE_SLOWDOWN) {
                    break;
                }
                let c = Case { func, size };
                let v = runnable().into_iter().find(|v| v.name == vname).unwrap();
                ns = ns.min(measure(&c, Some(&v), reps).unwrap_or_else(|e| fail(e)).2);
            }
            if ns > rec * (1.0 + GATE_SLOWDOWN) {
                bad.push(format!(
                    "{} {} size={size}: min {ns:.0}ns vs recorded {rec:.0}ns (+{:.0}%)",
                    p[0],
                    p[1],
                    (ns / rec - 1.0) * 100.0
                ));
            }
        }
        if !bad.is_empty() {
            fail(format!(
                "GATE regression over {:.0}%:\n{}",
                GATE_SLOWDOWN * 100.0,
                bad.join("\n")
            ));
        }
        println!("gate ok against {}", path.display());
    }
    if a.record {
        let mut out = String::from("function\tvariant\tsize\tmin_ns\tmedian_ns\tbaseline_ns\n");
        for (f, v, s, min, med, base) in &rows {
            out.push_str(&format!("{f}\t{v}\t{s}\t{min:.0}\t{med:.0}\t{base:.0}\n"));
        }
        if let Some(d) = path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        std::fs::write(&path, out)
            .unwrap_or_else(|e| fail(format!("{} E0404 {e}", path.display())));
        println!("recorded {}", path.display());
    }
}
