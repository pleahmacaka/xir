//! End-to-end tests through the `xir` binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn xir(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xir"))
        .args(args)
        .output()
        .expect("spawn xir")
}

fn text(o: &[u8]) -> String {
    String::from_utf8_lossy(o).into_owned()
}

fn scratch(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR")).join("xir-tests");
    std::fs::create_dir_all(&d).unwrap();
    d.join(name)
}

fn write(name: &str, src: &str) -> String {
    let p = scratch(name);
    std::fs::write(&p, src).unwrap();
    p.to_string_lossy().into_owned()
}

fn expectations(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|l| l.strip_prefix("// expect: ").map(str::to_string))
        .collect()
}

fn flags(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|l| l.strip_prefix("// flags: "))
        .flat_map(|l| l.split_whitespace().map(str::to_string))
        .collect()
}

#[test]
fn run_programs_match_expected_stdout() {
    for e in std::fs::read_dir("tests/run").unwrap() {
        let p = e.unwrap().path();
        let mut args = vec![
            "run".to_string(),
            p.to_str().unwrap().to_string(),
            "--target".into(),
            "host".into(),
        ];
        args.extend(flags(&p));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let o = xir(&args);
        assert!(o.status.success(), "{}: {}", p.display(), text(&o.stderr));
        assert_eq!(
            text(&o.stdout).trim_end_matches('\n'),
            expectations(&p).join("\n"),
            "{}",
            p.display()
        );
    }
}

#[test]
fn fail_programs_report_expected_diagnostics() {
    for e in std::fs::read_dir("tests/fail").unwrap() {
        let p = e.unwrap().path();
        let o = xir(&["check", p.to_str().unwrap()]);
        assert_eq!(o.status.code(), Some(1));
        let got: Vec<String> = text(&o.stderr)
            .lines()
            .map(|l| l.rsplit_once('/').map_or(l, |(_, r)| r).to_string())
            .collect();
        assert_eq!(got, expectations(&p), "{}", p.display());
    }
}

#[test]
fn hello_builds_and_verifies_for_x86_64_and_aarch64() {
    let targets = [
        ("x86_64-unknown-linux-gnu", "x86-64-v3"),
        ("aarch64-unknown-linux-gnu", "neoverse-n1"),
    ];
    for (triple, cpu) in targets {
        let out = scratch(&format!("hello-{cpu}.exb"));
        let out = out.to_str().unwrap();
        let b = xir(&[
            "build",
            "examples/hello.xr",
            "--target",
            triple,
            "--cpu",
            cpu,
            "-o",
            out,
        ]);
        assert!(b.status.success(), "{}", text(&b.stderr));
        let v = xir(&["verify", out, "--target", triple, "--cpu", cpu]);
        assert!(v.status.success(), "{}", text(&v.stderr));
        let ir = text(&xir(&["ir", out]).stdout);
        assert!(ir.contains(&format!("target triple = \"{triple}\"")));
        assert!(ir.contains(&format!("\"target-cpu\"=\"{cpu}\"")));
        assert!(ir.contains("!DICompileUnit"), "debug info present");
    }
}

#[test]
fn hello_runs_through_jit() {
    let o = xir(&["run", "examples/hello.xr", "--target", "host"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "0 1 1 2 3 5 8 13 21 34 55 \n168\n");
}

#[cfg(target_arch = "x86_64")]
#[test]
fn foreign_artifact_is_rejected_on_host() {
    let out = scratch("foreign.exb");
    let out = out.to_str().unwrap();
    let b = xir(&[
        "build",
        "examples/hello.xr",
        "--target",
        "aarch64-unknown-linux-gnu",
        "--cpu",
        "generic",
        "-o",
        out,
    ]);
    assert!(b.status.success());
    for cmd in ["verify", "run"] {
        let o = xir(&[cmd, out]);
        assert_eq!(o.status.code(), Some(1));
        assert!(text(&o.stderr).contains(" E0303 "), "{}", text(&o.stderr));
    }
}

#[test]
fn runtime_traps_report_location_and_code() {
    let cases = [
        ("let x: i32 = 2147483647\n  let y = x + 1", "3:13 R0001"),
        ("let d = 0\n  let y = 10 / d", "3:14 R0002"),
        (
            "let mut a = [1, 2]\n  let mut i = 0\n  while true {\n    a[i] = 0\n    i += 1\n  }",
            "5:6 R0003",
        ),
        ("let s = 64\n  let y = 1 << s", "3:13 R0004"),
        ("let v = -1\n  let u = v as u32", "3:13 R0005"),
        ("let f = 1e20\n  let i = f as i64", "3:13 R0005"),
        (
            "let m = -9223372036854775808\n  let q = m / -1",
            "3:13 R0001",
        ),
        ("let x: u8 = 0\n  let y = x - 1", "3:13 R0001"),
        ("let x: i64 = 300\n  let y = x as u8", "3:13 R0005"),
        ("let n = 0.0 / 0.0\n  let y = n as i32", "3:13 R0005"),
    ];
    for (i, (body, want)) in cases.iter().enumerate() {
        let f = write(
            &format!("trap{i}.xr"),
            &format!("fn main() {{\n  {body}\n}}\n"),
        );
        let o = xir(&["run", &f, "--target", "host"]);
        assert_eq!(o.status.code(), Some(101), "{body}");
        let err = text(&o.stderr);
        assert!(err.starts_with(&f) && err.contains(want), "{body}: {err}");
    }
}

#[test]
fn main_exit_code_is_returned() {
    let f = write("exit.xr", "fn main() -> i32 {\n  ret 7\n}\n");
    assert_eq!(xir(&["run", &f, "--target", "host"]).status.code(), Some(7));
}

#[test]
fn every_build_names_its_target() {
    let f = write("t.xr", "fn main() {\n}\n");
    let cases: [(&[&str], &str); 5] = [
        (&[], "E0304"),
        (&["--target", "x86_64-linux-gnu"], "E0304"),
        (
            &["--target", "x86_64-linux-gnu", "--cpu", "potato"],
            "E0302",
        ),
        (
            &["--target", "riscv64-linux-gnu", "--cpu", "generic"],
            "E0301",
        ),
        (
            &[
                "--target",
                "x86_64-linux-gnu",
                "--cpu",
                "znver4",
                "--features",
                "+avx9",
            ],
            "E0305",
        ),
    ];
    for (args, code) in cases {
        let mut a = vec!["build", f.as_str()];
        a.extend_from_slice(args);
        let o = xir(&a);
        assert_eq!(o.status.code(), Some(1));
        assert!(
            text(&o.stderr).contains(code),
            "{args:?}: {}",
            text(&o.stderr)
        );
    }
}

#[test]
fn damaged_artifacts_are_rejected() {
    let out = scratch("damaged.exb");
    let out = out.to_str().unwrap();
    assert!(
        xir(&["build", "examples/hello.xr", "--target", "host", "-o", out])
            .status
            .success()
    );
    let bytes = std::fs::read(out).unwrap();

    // header cpu edited: IR target-cpu disagrees
    let s = String::from_utf8_lossy(&bytes);
    let cpu_line = s
        .lines()
        .find(|l| l.starts_with("cpu="))
        .unwrap()
        .to_string();
    let host_cpu = cpu_line.trim_start_matches("cpu=");
    let other = match (cfg!(target_arch = "aarch64"), host_cpu) {
        (false, "x86-64") => "x86-64-v2",
        (false, _) => "x86-64",
        (true, "generic") => "cortex-a53",
        (true, _) => "generic",
    };
    let mut edited = Vec::new();
    let pos = bytes
        .windows(cpu_line.len())
        .position(|w| w == cpu_line.as_bytes())
        .unwrap();
    edited.extend_from_slice(&bytes[..pos]);
    edited.extend_from_slice(format!("cpu={other}").as_bytes());
    edited.extend_from_slice(&bytes[pos + cpu_line.len()..]);
    let p = write("edited.exb", "");
    std::fs::write(&p, &edited).unwrap();
    let o = xir(&["verify", &p]);
    assert!(text(&o.stderr).contains(" E0403 "), "{}", text(&o.stderr));

    // truncated bitcode
    std::fs::write(&p, &bytes[..bytes.len() - 10]).unwrap();
    let o = xir(&["verify", &p]);
    assert!(text(&o.stderr).contains(" E0401 "), "{}", text(&o.stderr));
}

/// The built-in reference is the documentation: every example in it must build,
/// run and print exactly what it says, or fail with the code it names.
#[test]
fn help_examples_do_what_they_say() {
    let o = xir(&["help", "all"]);
    assert!(o.status.success());
    let all = text(&o.stdout);
    let dir = scratch("help-examples");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut blocks = Vec::new();
    let mut rest = all.as_str();
    while let Some(i) = rest.find("```xr") {
        let after = &rest[i + 5..];
        let (attrs, body) = after.split_once('\n').unwrap();
        let end = body.find("```").expect("unterminated example");
        let attr = |k: &str| {
            attrs
                .split_whitespace()
                .find_map(|a| a.strip_prefix(&format!("{k}=")))
                .map(str::to_string)
        };
        let file = dir.join(attr("file").expect("example without file="));
        std::fs::write(&file, &body[..end]).unwrap();
        blocks.push((file, attr("expect"), body[..end].to_string()));
        rest = &body[end + 3..];
    }
    assert!(blocks.len() >= 10, "only {} examples", blocks.len());
    for (file, expect, body) in &blocks {
        let f = file.to_str().unwrap();
        if !body.contains("fn main") {
            let o = xir(&["check", f]);
            assert!(o.status.success(), "{f}: {}", text(&o.stderr));
            continue;
        }
        let o = xir(&["run", f, "--target", "host", "--no-cache"]);
        let (out, err) = (text(&o.stdout), text(&o.stderr));
        match expect {
            Some(code) => assert!(err.contains(&format!(" {code} ")), "{f}: {err}"),
            None => {
                assert!(o.status.success() && err.is_empty(), "{f}: {err}");
                let want: String = body
                    .lines()
                    .filter_map(|l| l.strip_prefix("// prints: "))
                    .map(|l| format!("{l}\n"))
                    .collect();
                assert_eq!(out, want, "{f}");
            }
        }
    }
}

#[test]
fn explain_gives_long_form() {
    let o = xir(&["--explain", "E0303"]);
    assert!(o.status.success());
    assert!(text(&o.stdout).starts_with("E0303 "));
}

// ---------- step 2: runtime model ----------

const CONCURRENT: &str = r#"
fn work(id: i64, ms: i64) -> i64 {
  sleep_ms(ms)
  ret id
}

fn main() {
  let mut i = 0
  let mut acc = 0
  while i < 50 {
    let a = spawn work(i, 3)
    let b = spawn work(i + 1, 1)
    acc += wait(a) + wait(b)
    i += 1
  }
  println(acc)
}
"#;

#[test]
fn concurrent_program_runs_without_leaks() {
    let f = write("conc.xr", CONCURRENT);
    // the runtime's exit check fails the run (R0007) if any task, region or frame is alive
    let o = xir(&["run", &f, "--target", "host"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "2500\n");
    assert!(!text(&o.stderr).contains("R0007"));
}

#[test]
fn deterministic_mode_repeats_interleavings() {
    let f = write(
        "det.xr",
        "fn w(id: i64) {\n  let mut i = 0\n  while i < 4 {\n    print(id)\n    yield_now()\n    i += 1\n  }\n}\nfn main() {\n  let a = spawn w(1)\n  let b = spawn w(2)\n  let c = spawn w(3)\n  sleep_ms(5000)\n  println(\" \", now_ns() / 1000000)\n}\n",
    );
    let run = |seed: &str| text(&xir(&["run", &f, "--target", "host", "--test-seed", seed]).stdout);
    let a = run("4");
    assert_eq!(a, run("4"), "same seed, same schedule");
    // virtual time: the 5 s sleep takes no wall time and reads back exactly
    assert!(a.ends_with(" 5000\n"), "{a}");
    let distinct: std::collections::HashSet<String> = (1..8).map(|s| run(&s.to_string())).collect();
    assert!(distinct.len() > 1, "seeds explore different interleavings");
}

#[test]
fn io_is_sandboxed_to_the_allow_list() {
    let dir = scratch("io");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("in.txt"), "a\nb\nc\n").unwrap();
    let d = dir.to_str().unwrap();
    let src = format!(
        "fn lines(p: str) -> res[i64] {{\n  let data = read_file(p)?\n  ret ok(count(data, 10u8))\n}}\nfn main() {{\n  println(val(lines(\"{d}/in.txt\")))\n  println(err(lines(\"{d}/none.txt\")))\n  println(val(write_file(\"{d}/out.txt\", \"xyz\")))\n  println(err(lines(\"/etc/hostname\")))\n}}\n"
    );
    // a literal path outside the list is rejected at build time
    let f = write(
        "io0.xr",
        "fn main() {\n  let r = read_file(\"/etc/hostname\")\n}\n",
    );
    let o = xir(&["run", &f, "--target", "host", "--fs-allow", d]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        text(&o.stderr).contains("io0.xr:2:21 E0801 `/etc/hostname` is outside the fs allow-list"),
        "{}",
        text(&o.stderr)
    );
    // through a variable the build cannot see it: the runtime denies it with EACCES (13)
    let f = write("io.xr", &src);
    let o = xir(&["run", &f, "--target", "host", "--fs-allow", d]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "3\n2\n3\n13\n");
    assert_eq!(std::fs::read_to_string(dir.join("out.txt")).unwrap(), "xyz");
}

#[test]
fn async_traps_carry_the_task_stack() {
    let f = write(
        "atrap.xr",
        "fn inner(n: i64) -> i64 {\n  sleep_ms(1)\n  ret 10 / n\n}\nfn outer(n: i64) -> i64 {\n  ret inner(n)\n}\nfn main() {\n  let t = spawn outer(0)\n  println(wait(t))\n}\n",
    );
    let o = xir(&["run", &f, "--target", "host"]);
    assert_eq!(o.status.code(), Some(101));
    let e = text(&o.stderr);
    assert!(
        e.contains("atrap.xr:3:10 R0002 division by zero in inner | async: outer@"),
        "{e}"
    );
    assert!(e.contains("atrap.xr:6:7 <- outer spawned at main@"), "{e}");
}

#[test]
fn module_is_replaced_at_a_spawn_boundary() {
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc;
    use std::time::Duration;
    let dir = scratch("hot");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir_s = dir.to_str().unwrap().to_string();
    std::fs::write(
        dir.join("worker.xr"),
        "fn step(i: i64) -> i64 {\n  ret i\n}\n",
    )
    .unwrap();
    // spawns until the test creates `stop`; each spawn is a replacement point
    let app = dir.join("app.xr");
    std::fs::write(
        &app,
        format!(
            "use worker\nfn job(i: i64) -> i64 {{\n  ret worker.step(i)\n}}\nfn main() {{\n  let mut i = 0\n  while i < 4000 {{\n    let t = spawn job(1)\n    println(wait(t))\n    if !is_err(read_file(\"{dir_s}/stop\")) {{ break }}\n    sleep_ms(10)\n    i += 1\n  }}\n}}\n"
        ),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_xir"))
        .args([
            "run",
            app.to_str().unwrap(),
            "--target",
            "host",
            "--fs-allow",
            &dir_s,
            "--no-cache",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // stream both outputs as lines so each step waits for what the program did,
    // not for a fixed time (emulated targets start much slower)
    let (tx, rx) = mpsc::channel::<(bool, String)>();
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let t1 = tx.clone();
    std::thread::spawn(move || {
        for l in BufReader::new(out).lines().map_while(Result::ok) {
            let _ = t1.send((false, l));
        }
    });
    std::thread::spawn(move || {
        for l in BufReader::new(err).lines().map_while(Result::ok) {
            let _ = tx.send((true, l));
        }
    });
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut wait_for = |want: &dyn Fn(bool, &str) -> bool| loop {
        let (is_err, l) = rx
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|_| panic!("timed out\nstdout: {stdout:?}\nstderr: {stderr:?}"));
        let hit = want(is_err, &l);
        if is_err {
            stderr.push(l)
        } else {
            stdout.push(l)
        }
        if hit {
            return (stdout.clone(), stderr.clone());
        }
    };
    wait_for(&|e, l| !e && l == "1");
    std::fs::write(
        dir.join("worker.xr"),
        "fn step(i: i64) -> i64 {\n  ret i * 100\n}\n",
    )
    .unwrap();
    let (_, err) = wait_for(&|e, l| !e && l == "100");
    assert!(
        err.iter()
            .any(|l| l.contains("module worker reloaded (gen 1)")),
        "{err:?}"
    );
    // an interface change is refused; the running generation stays
    std::fs::write(
        dir.join("worker.xr"),
        "fn step(i: i64, j: i64) -> i64 {\n  ret 0\n}\n",
    )
    .unwrap();
    wait_for(&|e, l| e && l.contains("module worker kept at gen 1"));
    std::fs::write(dir.join("stop"), "").unwrap();
    let status = child.wait().unwrap();
    // the reader threads end at EOF, which closes the channel
    let (mut out, mut err) = (stdout, stderr);
    for (is_err, l) in rx.iter() {
        if is_err { err.push(l) } else { out.push(l) }
    }
    assert!(status.success(), "{err:?}");
    assert!(err.iter().any(|l| l.contains("E0901")), "{err:?}");
    assert_eq!(out.last().map(String::as_str), Some("100"), "{out:?}");
}

#[test]
fn profiler_reports_waits_and_exports_a_trace() {
    let f = write("prof.xr", CONCURRENT);
    let trace = scratch("prof.json");
    let o = xir(&[
        "prof",
        &f,
        "--target",
        "host",
        "--trace",
        trace.to_str().unwrap(),
    ]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let e = text(&o.stderr);
    assert!(
        e.contains("task\tparent\tlabel\tcpu_ms\tio_ms\tsleep_ms\tsched_ms\tjoin_ms"),
        "{e}"
    );
    assert!(e.contains("work spawned at main@"), "{e}");
    assert!(e.contains("critical_path\tmain"), "{e}");
    assert!(e.contains("region\tpeak_bytes\tallocs"), "{e}");
    let t = std::fs::read_to_string(&trace).unwrap();
    assert!(t.starts_with("{\"traceEvents\":["), "{t}");
    assert!(t.contains("\"ph\":\"X\""));
}

#[test]
fn cached_objects_skip_codegen_on_the_second_run() {
    let f = write("cache.xr", "fn main() -> i32 {\n  ret 7\n}\n");
    let cache = scratch("cache-dir");
    let _ = std::fs::remove_dir_all(&cache);
    let bench = |runs: &str| {
        let o = Command::new(env!("CARGO_BIN_EXE_xir"))
            .args(["bench", &f, "--target", "host", "--runs", runs])
            .env("XIR_CACHE_DIR", &cache)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", text(&o.stderr));
        text(&o.stdout)
    };
    let out = bench("3");
    assert!(out.contains("jit_mode\tcold,cached,cached"), "{out}");
    assert!(out.contains("exit_code\t7"), "{out}");
    for stage in ["front", "codegen", "opt", "jit", "run"] {
        assert!(
            out.lines().any(|l| l.starts_with(&format!("{stage}\t"))),
            "{out}"
        );
    }
}

// ---------- step 3: library ----------

#[test]
fn library_matches_its_oracles() {
    let o = xir(&["lib", "fuzz", "--iters", "1500", "--seed", "11"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let l = text(&xir(&["lib", "list"]).stdout);
    for f in ["sort", "sum", "count", "find", "edit_distance"] {
        assert!(l.lines().any(|x| x.starts_with(&format!("{f}\t"))), "{l}");
    }
}

#[test]
fn sum_traps_instead_of_wrapping() {
    let f = write(
        "sum.xr",
        "fn main() {\n  let mut b = buf(3, 9223372036854775807)\n  println(sum(b))\n}\n",
    );
    let o = xir(&["run", &f, "--target", "host"]);
    assert_eq!(o.status.code(), Some(101));
    assert!(
        text(&o.stderr).contains("sum.xr:3:11 R0001 integer overflow"),
        "{}",
        text(&o.stderr)
    );
}

#[test]
fn perf_gate_compares_against_the_record() {
    let dir = scratch("perf");
    let _ = std::fs::remove_dir_all(&dir);
    let lib = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_xir"))
            .arg("lib")
            .args(args)
            .env("XIR_PERF_DIR", &dir)
            .output()
            .unwrap()
    };
    let o = lib(&["bench", "--quick", "--record"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let rec = std::fs::read_dir(&dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let body = std::fs::read_to_string(&rec).unwrap();
    assert!(
        body.starts_with("function\tvariant\tsize\tmin_ns\tmedian_ns\tbaseline_ns\n"),
        "{body}"
    );
    // a record the current code cannot match: the gate must fail
    let fast: Vec<String> = body
        .lines()
        .enumerate()
        .map(|(i, l)| {
            let mut p: Vec<&str> = l.split('\t').collect();
            if i > 0 {
                p[3] = "1";
            }
            p.join("\t")
        })
        .collect();
    std::fs::write(&rec, fast.join("\n")).unwrap();
    let o = lib(&["bench", "--quick", "--gate"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        text(&o.stderr).contains("GATE regression"),
        "{}",
        text(&o.stderr)
    );
}
