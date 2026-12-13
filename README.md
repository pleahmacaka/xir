# Xir

Agent-first systems language, one thin step above LLVM IR. Source files are `.xr`; the build artifact is `.exb` (execution binary). See [PLAN.md](PLAN.md) for the design.

Status: **Steps 1 to 3 done**: compiler spine, runtime model (regions, async, structured concurrency, fs sandbox, module replacement), library with oracles, profiler and benchmarks.

## Build

Needs Rust (edition 2024) and LLVM 18 with `llvm-config` on `PATH` (shared `libLLVM`).

```bash
cargo build --release
cargo test
```

On NixOS: `nix develop` (flake provided, not yet tested on NixOS).

## CLI

```
xir check <file.xr>                                   own checks only, no LLVM
xir build <file.xr> --target <triple|host> [--cpu <name>] [--features <+a,-b>] [--fs-allow <abs path>]... [-o out.exb]
xir verify <file.exb> [--target <triple> --cpu <name> [--features <list>]]   destination defaults to this host
xir run <file.exb|file.xr> [build flags] [--test-seed <n>] [--no-cache]
xir prof <file.exb|file.xr> [build flags] [--test-seed <n>] [--trace out.json]
xir bench <file.xr> --target <triple|host> [--runs <n>]
xir ir <file.exb>                                     print the IR inside
xir lib list | fuzz [--iters n] [--seed n] | bench [--record] [--gate] [--quick]
xir --explain <CODE>                                  long form of a diagnostic
```

- Every build names its target. `host` resolves to concrete triple, CPU and features at build time. Supported: x86_64 and aarch64 Linux. CPU and feature names are validated against LLVM's tables (`scripts/gen-cpus.sh` regenerates them).
- `run` gates on the same verify + target match a destination device runs.
- `--test-seed` runs with a seeded scheduler and virtual time: the same seed gives the same interleaving.
- Caches (`$XIR_CACHE_DIR`, default `~/.cache/xir`): built artifacts keyed by sources, target and compiler; machine code keyed by bitcode and target. `--no-cache` turns both off.

## Language

```
use worker                             // worker.xr next to this file; replaceable at run time

ext fn putchar(c: i32) -> i32          // C ABI import

fn load(path: str) -> res[i64] {       // errors are values: res[T] = value or nonzero code
  let data = read_file(path)?          // ? returns the error to the caller
  ret ok(count(data, 10u8))
}

fn squares(n: i64) -> buf[i64] {       // buffers live in regions inferred by the compiler
  let mut b = buf(n, 0)
  let mut i = 0
  while i < n {
    b[i] = i * i
    i += 1
  }
  ret b                                // allocated in the caller's region
}

sync fn add(a: i64, b: i64) -> i64 {   // asserted never to suspend (E0701 otherwise)
  ret a + b
}

fn main() -> i32 {
  let t = spawn worker.step(1)         // child task; the scope joins it before returning
  let n = load("/data/in.txt")
  if is_err(n) { ret err(n) }
  println("lines ", val(n), " step ", wait(t))
  ret 0
}
```

- Types: `i8..i64 u8..u64 f32 f64 bool [T; N] str buf[T] res[T] task[T]`. No implicit conversions; `as` converts (checked).
- Statements end at newline or `;`. `else` goes on the same line as `}`.
- Async by default: a function that may suspend becomes a stackless LLVM coroutine; calls look sequential and are awaited in place. `sync fn` asserts the opposite.
- Structured concurrency: `spawn f(..)` returns `task[T]`, read with `wait(t)`. Task handles never leave their scope (E0602); every scope joins its children before its region is freed.
- Regions: a function frame, one loop iteration, or the caller's return region. A value allocated in an iteration may not escape it (E0601). No GC, no ownership syntax.
- Builtins: `len buf copy print println sleep_ms yield_now now_ns read_file write_file wait is_err val err ok fail` and the library below.

Safety policy, always on: integer overflow, division by zero, `MIN / -1`, shift amount, lossy `as`, bounds, and `res` misuse trap with a location. LLVM removes checks it can prove unnecessary (see `xir ir`).

## Library

One intent-level function per task, fixed semantics, variant picked at compile time from the pinned target (`generic`, `avx2`, `neon`), never by runtime dispatch.

| function | meaning | oracle |
|---|---|---|
| `sort(b: buf[i64])` | ascending, in place | insertion sort |
| `sum(b: buf[i64]) -> i64` | exact sum, R0001 if it does not fit | i128 accumulation |
| `count(b, v: u8) -> i64` | occurrences of a byte | byte loop |
| `find(hay, needle) -> i64` | first index or -1 | every window compared |
| `edit_distance(a, b) -> i64` | Levenshtein distance | Wagner-Fischer |

`sort` is a parallel MSD radix sort (scoped worker threads inside the call, std sort under 128K elements, O(n) exit for sorted or reversed input).

`xir lib fuzz` compares every variant with its oracle. `xir lib bench --record` writes `perf/<triple>.<cpu>.tsv`; `--gate` fails on an oracle mismatch or a slowdown over 15% against that record.

## Runtime

- Executor: one thread runs all Xir code; each task keeps a stack of coroutine handles. IO runs on a small thread pool.
- fs sandbox: build-time allow-list; constant paths are checked at compile time (E0801); at run time every path is resolved and checked, and the IO threads restrict themselves with Landlock when the kernel has it. A denied access returns error 13.
- Module replacement: on each `spawn`, changed module sources are recompiled in-process; new tasks use the new generation, running tasks keep theirs. The interface must not change (E0901). Old generations are unloaded once no task uses them.
- Async stack traces: a trap prints the task's call sites and where it was spawned:
  `a.xr:3:10 R0002 division by zero in inner | async: outer@a.xr:6:7 <- outer spawned at main@a.xr:9:11`
- Leak check at exit: tasks, regions and coroutine frames alive must all be zero (R0007).

## Profiler and benchmarks

`xir prof` prints, per task: CPU, IO wait, sleep, scheduler wait and join wait, resumes, and hardware instructions/cycles (`n/a` where perf counters are unavailable); peak bytes per region; and the critical path through joins. `--trace out.json` writes Chrome trace events for Perfetto.

`xir bench` times each stage (front, codegen, opt, jit, run) over several runs and reports the target line, `jit_mode` (cold or cached) and a noise warning when the spread is high.

## Diagnostics

One line per item, duplicates grouped:

```
src/a.xr:12:5 E0214 expression result is unused (+1 more at 17:5)
src/a.xr:3:13 R0001 integer overflow in f          runtime trap, exit 101
```

`E00xx` lexer, `E01xx` parser, `E02xx` checks, `E03xx` target, `E04xx` artifact, `E05xx` JIT, `E06xx` regions, `E07xx` async, `E08xx` fs, `E09xx` modules, `R00xx` runtime.

## exb artifact

Text header, blank line, optimized LLVM bitcode with debug info (main module, then each used module):

```
XIRB 2
triple=x86_64-unknown-linux-gnu
cpu=x86-64-v3
features=
fs=/var/data
source=app.xr
slot=worker.step
module=worker	/abs/worker.xr	5120	step(i64)->i64 async=false alias=[]
bitcode=6416
```

`verify` checks: LLVM verifier on every module, header vs IR (`triple`, per-function `target-cpu`), and that the destination can run it (same arch/OS/env; same CPU, or a CPU whose implied features the destination has).
