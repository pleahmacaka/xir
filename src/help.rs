//! The language reference, built into the CLI: `xir help [topic]`.
//! Tests keep it true: every ```xr block is built and run (its `// prints:` lines
//! are the exact stdout, `expect=CODE` blocks must fail with that code), and the
//! builtin table and code list must match the compiler.

use crate::diag;

/// (name, one-line summary, body)
pub const TOPICS: &[(&str, &str, &str)] = &[
    (
        "start",
        "first program, the edit loop, where to look next",
        START,
    ),
    (
        "syntax",
        "items, statements, expressions, literals, precedence",
        SYNTAX,
    ),
    (
        "types",
        "scalar, array, str, buf, res, task; conversions",
        TYPES,
    ),
    ("builtins", "every builtin with signature and meaning", ""),
    (
        "memory",
        "regions: frame, loop iteration, return region",
        MEMORY,
    ),
    (
        "async",
        "async by default, sync fn, spawn/wait, determinism",
        ASYNC,
    ),
    (
        "errors",
        "res[T], ?, runtime traps, the safety policy",
        ERRORS,
    ),
    (
        "modules",
        "use, cross-module calls, replacement while running",
        MODULES,
    ),
    ("fs", "build-time allow-list, run-time checks, Landlock", FS),
    ("ffi", "ext fn: calling C", FFI),
    (
        "targets",
        "pinned targets, verify, run gate, caches",
        TARGETS,
    ),
    ("exb", "the build artifact format", EXB),
    (
        "lib",
        "library kernels, variants, fuzz, perf records, gate",
        LIB,
    ),
    ("prof", "profiler, trace export, pipeline benchmark", PROF),
    ("diag", "diagnostic format and code ranges", DIAG),
    ("codes", "every diagnostic code, one line each", ""),
    ("design", "core decisions and non-goals", DESIGN),
];

/// (name, signature, suspends, meaning). Must list exactly `check::BUILTINS`.
pub const BUILTINS: &[(&str, &str, bool, &str)] = &[
    (
        "len",
        "len(x) -> i64",
        false,
        "element count of an array, buf or str",
    ),
    (
        "buf",
        "buf(n: int, fill: T) -> buf[T]",
        false,
        "new buffer of n scalars in the current region",
    ),
    (
        "copy",
        "copy(dst: buf[T], src: buf[T])",
        false,
        "copy min(len) elements from src to dst",
    ),
    (
        "print",
        "print(a, b, ...)",
        false,
        "write scalars, str or buf[u8] to stdout; all args are evaluated first",
    ),
    (
        "println",
        "println(a, b, ...)",
        false,
        "print, then a newline",
    ),
    (
        "sleep_ms",
        "sleep_ms(ms: i64)",
        true,
        "suspend the task (virtual time under --test-seed)",
    ),
    (
        "yield_now",
        "yield_now()",
        true,
        "let other ready tasks run",
    ),
    (
        "now_ns",
        "now_ns() -> i64",
        false,
        "monotonic nanoseconds (virtual under --test-seed)",
    ),
    (
        "read_file",
        "read_file(path: str|buf[u8]) -> res[buf[u8]]",
        true,
        "whole file; error code is the errno (13 if outside the fs allow-list)",
    ),
    (
        "write_file",
        "write_file(path: str|buf[u8], data: str|buf[u8]) -> res[i64]",
        true,
        "create or truncate; ok value is bytes written",
    ),
    (
        "wait",
        "wait(t: task[T]) -> T",
        true,
        "join a child task and take its result",
    ),
    (
        "is_err",
        "is_err(r: res[T]) -> bool",
        false,
        "whether r holds an error",
    ),
    (
        "val",
        "val(r: res[T]) -> T",
        false,
        "the value; R0006 if r holds an error",
    ),
    (
        "err",
        "err(r: res[T]) -> i32",
        false,
        "the error code, 0 if r holds a value",
    ),
    ("ok", "ok(v: T) -> res[T]", false, "wrap a value"),
    (
        "fail",
        "fail(code: i32) -> res[T]",
        false,
        "an error with a nonzero code (R0006 on 0); T comes from context (E0224)",
    ),
    ("sort", "sort(b: buf[i64])", false, "ascending, in place"),
    (
        "sum",
        "sum(b: buf[i64]) -> i64",
        false,
        "exact sum; R0001 if it does not fit",
    ),
    (
        "count",
        "count(b: str|buf[u8], v: u8) -> i64",
        false,
        "occurrences of a byte",
    ),
    (
        "find",
        "find(hay: str|buf[u8], needle: str|buf[u8]) -> i64",
        false,
        "first index of needle, or -1",
    ),
    (
        "edit_distance",
        "edit_distance(a: str|buf[u8], b: str|buf[u8]) -> i64",
        false,
        "Levenshtein distance over bytes",
    ),
];

pub const USAGE: &str = "\
usage:
  xir help [topic|CODE]                 language reference (start here: xir help start)
  xir check <file.xr>                   own checks only, no LLVM
  xir build <file.xr> --target <triple|host> [--cpu <name>] [--features <+a,-b>] [--fs-allow <abs path>]... [-o <out.exb>]
  xir verify <file.exb> [--target <triple|host> --cpu <name> --features <list>]   (default destination: host)
  xir run <file.exb> [--test-seed <n>] [--no-cache]
  xir run <file.xr> --target <triple|host> [--cpu ..] [--features ..] [--fs-allow ..] [--test-seed <n>] [--no-cache]
  xir prof <file.exb|file.xr> [build flags] [--test-seed <n>] [--trace <out.json>]
  xir bench <file.xr> --target <triple|host> [build flags] [--runs <n>]
  xir ir <file.exb>
  xir lib list
  xir lib fuzz [--iters <n>] [--seed <n>]
  xir lib bench [function] [--record] [--gate] [--quick]
  xir --explain <CODE>";

/// Text for `xir help <arg>`: a topic, `all`, or a diagnostic code.
pub fn help(arg: Option<&str>) -> Option<String> {
    match arg {
        None => Some(index()),
        Some("all") => Some(
            TOPICS
                .iter()
                .map(|(n, _, _)| topic(n).unwrap())
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        Some(a) => topic(a).or_else(|| diag::explain(a).map(|t| format!("{a} {t}\n"))),
    }
}

fn index() -> String {
    let mut s = format!(
        "Xir: agent-first systems language, one thin step above LLVM IR. Sources `.xr`, artifact `.exb`.\n\n{USAGE}\n\ntopics (xir help <topic>, or xir help all):\n"
    );
    for (n, d, _) in TOPICS {
        s.push_str(&format!("  {n:<9} {d}\n"));
    }
    s.push_str("  <CODE>    long form of a diagnostic, e.g. xir help E0601\n");
    s
}

fn topic(name: &str) -> Option<String> {
    let (n, d, body) = TOPICS.iter().find(|t| t.0 == name)?;
    let body = match *n {
        "builtins" => builtins(),
        "codes" => codes(),
        _ => body.to_string(),
    };
    Some(format!("# {n}: {d}\n\n{}\n", body.trim_end()))
}

fn builtins() -> String {
    let mut s = String::from("name\tsignature\tsuspends\tmeaning\n");
    for (n, sig, susp, m) in BUILTINS {
        s.push_str(&format!(
            "{n}\t{sig}\t{}\t{m}\n",
            if *susp { "yes" } else { "no" }
        ));
    }
    s.push_str(
        "\nBuiltin names are reserved: no `fn` or `ext fn` may use them. Suspending builtins make the caller async (xir help async). The last five are library kernels (xir help lib).\n",
    );
    s
}

fn codes() -> String {
    let mut s = String::from("code\tsummary\n");
    for c in diag::CODES {
        let t = diag::explain(c).unwrap_or_default();
        let first = t.split(". ").next().unwrap_or(t).trim_end_matches('.');
        s.push_str(&format!("{c}\t{first}\n"));
    }
    s.push_str("\nxir help <CODE> (or xir --explain <CODE>) prints the full text.\n");
    s
}

const START: &str = r#"
A program is one `.xr` file with `fn main()` (or `fn main() -> i32`, the exit code), plus optional modules.

```xr file=hello.xr
// prints: hello from xir: 385
fn main() -> i32 {
  let names = "xir"
  let mut total = 0
  let mut i = 1
  while i <= 10 {
    total += i * i
    i += 1
  }
  println("hello from ", names, ": ", total)
  ret 0
}
```

Edit loop:
  xir check hello.xr                    fast own checks, no LLVM
  xir run hello.xr --target host        build (cached), verify, JIT, run
  xir build hello.xr --target x86_64-unknown-linux-gnu --cpu x86-64-v3 -o hello.exb
  xir run hello.exb                     on the destination: verify + target match, then run

Every diagnostic is one line, `file:line:col CODE message`; `xir help CODE` explains it.
Read next: syntax, types, builtins, memory, async, errors. `xir help all` prints everything.
"#;

const SYNTAX: &str = r#"
Lexical: ASCII only. `//` comments. Statements end at a newline or `;`; inside ( ) and [ ] newlines are ignored. `else` goes on the same line as the `}` before it.
Identifiers: [A-Za-z_][A-Za-z0-9_]*. Names starting with `xir_` and builtin names are reserved.
Keywords: fn ext sync use let mut ret if else while break continue true false as spawn

Items (top level only):
  use name                              module name.xr next to the main file
  fn f(a: T, b: U) -> R { ... }         async unless proven not to suspend
  sync fn f(..) -> R { ... }            asserted never to suspend (E0701)
  ext fn f(a: T) -> R                   C ABI import, scalars only

Statements:
  let x = e  |  let mut x: T = e        block scoped; shadowing allowed
  x = e  |  a[i] = e  |  a[i][j] = e    needs `mut`; also += -= *= /= %=
  if c { } else if c { } else { }
  while c { }  |  break  |  continue
  ret  |  ret e
  { ... }                               nested block
  f(..)                                 expression statements must be calls (E0214)

Expressions, loosest binding first:
level	operators	operands
1	||	bool, short-circuit
2	&&	bool, short-circuit
3	== != < <= > >=	same type on both sides; ordering needs int or float
4	|	int or bool
5	^	int or bool
6	&	int or bool
7	<< >>	int, same type both sides
8	+ -	int or float
9	* / %	int or float
10	-x !x	unary: - on signed int/float, ! on bool
11	e as T	checked conversion (xir help types)
12	f(..) m.f(..) a[i] e? spawn f(..)	call, module call, index, error propagation, child task

Literals:
  123  0x7f  0b1010  1_000  10u8  -5i32     untyped ints take the type the context expects, else i64
  1.5  2e10  1.0f32                        untyped floats: f32 if expected, else f64
  true false
  "text\n"                                 str; escapes \n \t \r \0 \\ \" \xHH
  [1, 2, 3]  [0u8; 20]  [[7; 3]; 2]        arrays: list or repeat

```xr file=syntax.xr
// prints: 17 5 -1 3 5.0
fn classify(n: i64) -> i64 {
  if n < 0 { ret -1 } else if n == 0 { ret 0 }
  ret 1
}

fn main() {
  let mut grid = [[0; 3]; 2]
  grid[1][2] = 0x10 | 0b1
  let mut k = 0; let mut odd = 0
  while true {
    k += 1
    if k > 9 { break }
    if k % 2 == 0 { continue }
    odd += 1
  }
  println(grid[1][2], " ", odd, " ", classify(-4), " ", 7 / 2, " ", 2.5 * 2.0)
}
```
"#;

const TYPES: &str = r#"
type	meaning
i8 i16 i32 i64 u8 u16 u32 u64	integers; overflow traps (R0001)
f32 f64	IEEE floats
bool	true/false
[T; N]	fixed array, local variables only; elements scalar or arrays
str	immutable bytes from a string literal; s[i] is u8
buf[T]	runtime-sized buffer of scalars, lives in a region (xir help memory)
res[T]	a value or a nonzero i32 error code (xir help errors)
task[T]	handle of a spawned child task (xir help async)

No implicit conversions: operands of a binary operator have one type (E0204). `as` converts:
  int <-> int        checked when the value may not fit (R0005)
  int <-> float      float -> int truncates toward zero, checked
  float <-> float
  bool -> int
Anything else is E0209. Functions take and return scalars, str, buf[T] and res[T]; arrays are passed as buf[T] (E0215).

```xr file=types.xr
// prints: 7.25 300 98 1 3
fn mean(b: buf[i64]) -> f64 {
  ret sum(b) as f64 / len(b) as f64
}

fn main() {
  let mut b = buf(4, 0)
  b[0] = 3; b[1] = 5; b[2] = 8; b[3] = 13
  let small: u8 = 200
  let wide = small as i64 + 100
  let s = "abc"
  println(mean(b), " ", wide, " ", s[1], " ", true as i32, " ", 3.99 as i64)
}
```
"#;

const MEMORY: &str = r#"
No GC and no ownership syntax. Every buf lives in a region the compiler infers:
region	freed when
function frame	the function returns
loop iteration	the iteration ends
caller's return region	the caller's region ends (a returned buf is allocated there directly)

Rules the escape check enforces:
  E0601  a value allocated in a loop iteration may not reach anything that outlives the iteration
  E0602  task handles stay in the scope that spawned them (no params, returns, or task results)
Fix for E0601: allocate before the loop, then fill with copy(dst, src) or element writes.
`xir prof` reports peak bytes per region.

```xr file=memory.xr
// prints: 4
fn squares(n: i64) -> buf[i64] {
  let mut b = buf(n, 0)          // allocated in the caller's region: safe to return
  let mut i = 0
  while i < n {
    b[i] = i * i
    i += 1
  }
  ret b
}

fn main() {
  let keep = buf(3, 0)
  let mut round = 0
  while round < 3 {
    let tmp = squares(3)         // per-iteration region, freed each round
    copy(keep, tmp)
    round += 1
  }
  println(keep[2])
}
```

```xr file=escape.xr expect=E0601
fn main() {
  let mut last = buf(1, 0)
  let mut i = 0
  while i < 3 {
    last = buf(1, i)             // escapes the iteration
    i += 1
  }
  println(last[0])
}
```
"#;

const ASYNC: &str = r#"
Async by default: a function that may suspend (a suspending builtin, spawn, or a call to such a function) compiles to a stackless LLVM coroutine. Calls look sequential and are awaited in place, so side effects keep source order.
`sync fn` asserts the function never suspends; a suspending call inside is E0701.

Structured concurrency is mandatory:
  let t = spawn f(args)     start a child task (Xir functions only, E0225); t: task[T]
  wait(t)                   join it and take the result
  every scope joins its unjoined children before its regions are freed; handles never escape it (E0602)
One executor thread runs all Xir code; IO runs on a small thread pool. Library kernels may use worker threads inside one call.
`--test-seed <n>` runs with a seeded scheduler and virtual time: the same seed gives the same interleaving and the same now_ns values.
A trap inside a task prints the async stack: call sites plus where each task was spawned.

```xr file=async.xr
// prints: 30
fn job(id: i64, ms: i64) -> i64 {
  sleep_ms(ms)
  ret id * 10
}

sync fn add(a: i64, b: i64) -> i64 {
  ret a + b
}

fn main() {
  let a = spawn job(1, 20)
  let b = spawn job(2, 5)
  let c = spawn job(3, 10)        // joined at the end of main even if never waited
  println(add(wait(a), wait(b)))
}
```

```xr file=sync_bad.xr expect=E0701
sync fn nap() {
  sleep_ms(1)
}
fn main() { nap() }
```
"#;

const ERRORS: &str = r#"
Errors are values; there are no exceptions.
  res[T]         a value or a nonzero i32 code
  ok(v)  fail(code)  is_err(r)  val(r)  err(r)
  e?             if e holds an error, return it from the current function (which must return res[T], E0223)
IO errors are the OS errno (2 not found, 13 denied).

Safety policy, always on, no build modes: integer overflow (R0001), division by zero (R0002), out-of-bounds index (R0003), oversized shift (R0004), lossy `as` (R0005), val() of an error or fail(0) (R0006) trap with file:line:col, code, function and the async stack. Exit code 101.
LLVM removes a check only where it proves it unnecessary (inspect with xir ir).

```xr file=errors.xr
// prints: 2024 22 true
fn parse_digit(c: u8) -> res[i64] {
  if c < 48 || c > 57 { ret fail(22) }
  ret ok((c - 48) as i64)
}

fn digits(s: str) -> res[i64] {
  let mut total = 0
  let mut i = 0
  while i < len(s) {
    total = total * 10 + parse_digit(s[i])?
    i += 1
  }
  ret ok(total)
}

fn main() -> i32 {
  let good = digits("2024")
  let bad = digits("20x4")
  println(val(good), " ", err(bad), " ", is_err(bad))
  ret 0
}
```
"#;

const MODULES: &str = r#"
`use name` loads name.xr from the main file's directory; call its functions as name.f(..). Modules cannot `use` other modules (E0902).
Replacement while running: at every spawn the runtime checks module sources; a changed module is recompiled in-process and new tasks use the new generation while running tasks keep theirs. The interface (names, parameter and return types, async-ness, aliasing) must stay the same, otherwise the edit is refused with E0901 and the running generation stays. Old generations are unloaded once no task uses them. The artifact records a hash of each module's source, so an edit made during the build is still picked up.

```xr file=worker.xr
fn step(i: i64) -> i64 {
  ret i * 2
}
```

```xr file=app.xr
// prints: 42
use worker

fn job(i: i64) -> i64 {
  ret worker.step(i)
}

fn main() {
  let t = spawn job(21)
  println(wait(t))
}
```
"#;

const FS: &str = r#"
Only the filesystem is restricted; everything else is trusted.
  build: --fs-allow <abs path> (repeatable) sets the allow-list, stored in the artifact
  compile time: a constant path outside the list is E0801
  run time: every path is resolved and prefix-checked; the IO threads also restrict themselves with Landlock when the kernel has it; a denied access returns error 13
Without --fs-allow no file access is allowed.

```xr file=fs.xr expect=E0801
fn main() -> i32 {
  let r = read_file("/etc/hostname")      // built without --fs-allow /etc
  if is_err(r) { ret err(r) }
  println(len(val(r)), " bytes")
  ret 0
}
```
"#;

const FFI: &str = r#"
`ext fn name(a: T) -> R` declares a C ABI function resolved from the running process (libc and anything else it exports). Parameters and result are scalars only (E0215). An unresolved symbol is E0501 at load time.

```xr file=ffi.xr
// prints: Hi
// prints: 7
ext fn putchar(c: i32) -> i32
ext fn abs(x: i32) -> i32

fn main() {
  putchar(72)
  putchar(105)
  putchar(10)
  println(abs(-7))
}
```
"#;

const TARGETS: &str = r#"
Every build names its target: --target <triple|host>, plus --cpu <name> unless host (E0304). `host` resolves to the concrete triple, CPU and features at build time. Supported: x86_64 and aarch64 Linux (E0301). CPU and feature names are checked against LLVM's tables (E0302, E0305). No runtime CPU dispatch and no multiversioning: library variants are chosen from the pinned target.
There is one build kind: optimized IR with debug info.

verify (also run before every `xir run`): LLVM verifier on every module (E0402), header vs IR (E0403), and the destination can run it (E0303): same arch/OS/env; same CPU, or a baseline CPU (x86-64-v2/v3/v4, generic) whose features the destination has; every +feature present.

Caches ($XIR_CACHE_DIR, default ~/.cache/xir): built artifacts keyed by sources, target and compiler; machine code keyed by bitcode and target. --no-cache turns both off.
"#;

const EXB: &str = r#"
Text header, a blank line, then LLVM bitcode with debug info: the main module, then each used module.

XIRB 3
triple=x86_64-unknown-linux-gnu
cpu=x86-64-v3
features=
fs=/var/data                         zero or more allow-list entries
source=app.xr
slot=worker.step                     cross-module call slots, in slot order
module=worker	/abs/worker.xr	5120	<source blake3>	step(i64)->i64 async=false alias=[]
bitcode=6416                         main module length

`xir ir file.exb` prints the IR inside.
"#;

const LIB: &str = r#"
One intent-level function per task, fixed semantics, no algorithm options. The variant for the pinned target is linked at compile time: generic, avx2 (x86_64 with avx2), neon (aarch64).
function	oracle	implementation
sort	insertion sort	parallel MSD radix sort; std sort under 128K elements; O(n) exit for sorted or reversed input
sum	i128 accumulation	split high/low halves, SIMD adds, exact overflow detection
count	byte loop	SIMD compare and accumulate
find	every window compared	SIMD (SWAR in generic) filter on first and last byte, then compare
edit_distance	Wagner-Fischer	Myers/Hyyro bit-parallel, multi-word for any length

A kernel may switch algorithms by input size or use worker threads; its result is defined by the oracle only.
  xir lib list                         functions and variants
  xir lib fuzz [--iters n] [--seed n]  every runnable variant against the oracle
  xir lib bench [function] [--quick]   time against the baseline
  xir lib bench --record               write perf/<triple>.<cpu>.tsv
  xir lib bench --gate                 fail on an oracle mismatch or >15% slowdown (min time, retried)
"#;

const PROF: &str = r#"
xir prof <file> [--trace out.json]
  per task: cpu, io wait, sleep, scheduler wait, join wait, resumes, hardware instructions/cycles (n/a without perf counters)
  peak bytes per region, and the critical path through joins
  --trace writes Chrome trace events (open in Perfetto)
Instrumented at the suspend/resume points the compiler already knows, so no interval is missed.

xir bench <file.xr> --target host [--runs n]
  times each stage (front, codegen, opt, jit, run) in fresh processes; reports the target, jit_mode (cold or cached per run) and a noise warning on high spread.
"#;

const DIAG: &str = r#"
One line per item, no JSON. Duplicates are grouped:
  src/a.xr:12:5 E0214 expression result is unused (+1 more at 17:5)
  src/a.xr:3:13 R0001 integer overflow in f            runtime trap, exit 101
Tables use a header row plus tab-separated value rows.

range	stage
E00xx	lexer
E01xx	parser
E02xx	checks
E03xx	target
E04xx	artifact
E05xx	JIT
E06xx	regions
E07xx	async
E08xx	fs
E09xx	modules
R00xx	runtime traps and checks

xir help codes lists every code; xir help <CODE> explains one.
"#;

const DESIGN: &str = r#"
Goal: a systems language written mainly by coding agents, one thin abstraction step above LLVM IR: enough to cut token waste, not enough to hide the machine. The fastest known implementation is always the default. Human readability and existing language standards are not goals.

area	decision
IR	lowers directly to LLVM IR; the LLVM verifier is part of the toolchain
library	one intent-level function per task, fastest variant for the target chosen at compile time, one fixed meaning
targets	every build names triple + CPU; no multiversioning, no runtime dispatch; hosted Linux
artifact	one build kind (exb): optimized IR with debug info plus target metadata; verified on the destination
execution	ORC JIT only, from IR or cached objects; code replaced per module at task scope boundaries
memory	no GC, no ownership syntax; regions inferred at compile time, escape check before LLVM
safety	overflow and bounds checks always on, removed only where proven unnecessary
concurrency	async by default, `sync` as an assertion, structured concurrency mandatory
permissions	trust by default; only fs restricted (allow-list, compile-time and run-time checks, Landlock)
diagnostics	one line per item, grouped duplicates, long form on request, tables as header + rows
profiler	built in, instrumented at suspend/resume points; CPU, IO, scheduler and join waits, critical path

Non-goals: bare-metal MCU targets, GC, ownership annotations, function multiversioning, JSON output, conformance to existing standards, human-readable library internals.
Limits today: neon variants and aarch64 runs are tested under qemu (scripts/test-aarch64.sh), not on hardware; hardware counters need a PMU (n/a in most VMs).
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_table_matches_the_checker() {
        let names: Vec<&str> = BUILTINS.iter().map(|b| b.0).collect();
        assert_eq!(names, crate::check::BUILTINS);
        for (n, sig, suspends, _) in BUILTINS {
            assert!(sig.starts_with(&format!("{n}(")), "{n}: {sig}");
            assert_eq!(*suspends, crate::check::builtin_suspends(n), "{n}");
        }
    }

    #[test]
    fn every_code_is_listed_and_explained() {
        for c in diag::CODES {
            assert!(diag::explain(c).is_some(), "{c} has no explanation");
        }
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for e in std::fs::read_dir(src).unwrap() {
            let p = e.unwrap().path();
            let text = std::fs::read_to_string(&p).unwrap();
            for (i, _) in text.match_indices('"') {
                let w = &text[i + 1..];
                if w.len() > 6
                    && (w.starts_with('E') || w.starts_with('R'))
                    && w[1..5].bytes().all(|b| b.is_ascii_digit())
                    && w.as_bytes()[5] == b'"'
                {
                    let code = &w[..5];
                    assert!(
                        diag::CODES.contains(&code),
                        "{} uses unlisted {code}",
                        p.display()
                    );
                }
            }
        }
    }

    #[test]
    fn every_topic_renders() {
        for (n, _, _) in TOPICS {
            let t = help(Some(n)).unwrap();
            assert!(t.lines().count() > 3, "{n}");
        }
        assert!(help(Some("E0601")).unwrap().starts_with("E0601 "));
        assert!(help(Some("nope")).is_none());
        let all = help(Some("all")).unwrap();
        for c in diag::CODES {
            assert!(all.contains(&format!("\n{c}\t")), "{c} missing from codes");
        }
    }
}
