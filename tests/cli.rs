//! End-to-end tests through the `xir` binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn xir(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xir")).args(args).output().expect("spawn xir")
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

#[test]
fn run_programs_match_expected_stdout() {
    for e in std::fs::read_dir("tests/run").unwrap() {
        let p = e.unwrap().path();
        let o = xir(&["run", p.to_str().unwrap(), "--target", "host"]);
        assert!(o.status.success(), "{}: {}", p.display(), text(&o.stderr));
        assert_eq!(text(&o.stdout), expectations(&p).join("\n"), "{}", p.display());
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
    let targets = [("x86_64-unknown-linux-gnu", "x86-64-v3"), ("aarch64-unknown-linux-gnu", "neoverse-n1")];
    for (triple, cpu) in targets {
        let out = scratch(&format!("hello-{cpu}.exb"));
        let out = out.to_str().unwrap();
        let b = xir(&["build", "examples/hello.xr", "--target", triple, "--cpu", cpu, "-o", out]);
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
    let b = xir(&["build", "examples/hello.xr", "--target", "aarch64-unknown-linux-gnu", "--cpu", "generic", "-o", out]);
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
        ("let mut a = [1, 2]\n  let mut i = 0\n  while true {\n    a[i] = 0\n    i += 1\n  }", "5:6 R0003"),
        ("let s = 64\n  let y = 1 << s", "3:13 R0004"),
        ("let v = -1\n  let u = v as u32", "3:13 R0005"),
        ("let f = 1e20\n  let i = f as i64", "3:13 R0005"),
        ("let m = -9223372036854775808\n  let q = m / -1", "3:13 R0001"),
        ("let x: u8 = 0\n  let y = x - 1", "3:13 R0001"),
        ("let x: i64 = 300\n  let y = x as u8", "3:13 R0005"),
        ("let n = 0.0 / 0.0\n  let y = n as i32", "3:13 R0005"),
    ];
    for (i, (body, want)) in cases.iter().enumerate() {
        let f = write(&format!("trap{i}.xr"), &format!("fn main() {{\n  {body}\n}}\n"));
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
        (&["--target", "x86_64-linux-gnu", "--cpu", "potato"], "E0302"),
        (&["--target", "riscv64-linux-gnu", "--cpu", "generic"], "E0301"),
        (&["--target", "x86_64-linux-gnu", "--cpu", "znver4", "--features", "+avx9"], "E0305"),
    ];
    for (args, code) in cases {
        let mut a = vec!["build", f.as_str()];
        a.extend_from_slice(args);
        let o = xir(&a);
        assert_eq!(o.status.code(), Some(1));
        assert!(text(&o.stderr).contains(code), "{args:?}: {}", text(&o.stderr));
    }
}

#[test]
fn damaged_artifacts_are_rejected() {
    let out = scratch("damaged.exb");
    let out = out.to_str().unwrap();
    assert!(xir(&["build", "examples/hello.xr", "--target", "host", "-o", out]).status.success());
    let bytes = std::fs::read(out).unwrap();

    // header cpu edited: IR target-cpu disagrees
    let s = String::from_utf8_lossy(&bytes);
    let cpu_line = s.lines().find(|l| l.starts_with("cpu=")).unwrap().to_string();
    let host_cpu = cpu_line.trim_start_matches("cpu=");
    let other = if host_cpu == "x86-64" { "x86-64-v2" } else { "x86-64" };
    let mut edited = Vec::new();
    let pos = bytes.windows(cpu_line.len()).position(|w| w == cpu_line.as_bytes()).unwrap();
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

#[test]
fn explain_gives_long_form() {
    let o = xir(&["--explain", "E0303"]);
    assert!(o.status.success());
    assert!(text(&o.stdout).starts_with("E0303 "));
}
