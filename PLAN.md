# Xir: Agent-First Systems Language

One-page plan. Status: Steps 1, 2 and 3 done.

Naming: language **Xir**, source extension `.xr`, CLI `xir`, build artifact **exb** (execution binary, `.exb`).

## Goal

A systems language written mainly by coding agents. It sits one thin abstraction step above LLVM IR: enough to cut token waste, not enough to hide the machine. The fastest known implementation is always the default. Human readability and existing language standards are not goals.

## Core decisions

| Area | Decision |
|---|---|
| IR | The language lowers directly to LLVM IR. LLVM IR and the LLVM verifier are first-class parts of the toolchain, not an escape hatch. |
| Standard library | SOTA-first. One intent-level function per task (e.g. `edit_distance(a, b)`), no algorithm options. The fastest implementation for the build target is selected at compile time. Output semantics are fixed to a single definition. |
| Targets | Every build names its target (triple + CPU). No function multiversioning, no runtime CPU dispatch. Hosted OS targets only, Linux first. |
| Artifact | One build kind (exb), no debug/release split: optimized IR with debug info, plus target metadata (triple, CPU, features, fs allow-list). The verifier and a target match check run against the artifact with the target specified, including on the destination device. |
| Execution | ORC JIT (LLVM's JIT framework) only. Two modes from the same pipeline: JIT, or cached objects. Code is replaced per module, at task scope boundaries. |
| Memory | No GC, no ownership syntax. Lifetimes are decided at compile time by region inference; a task scope is a region. The escape check is the language's own pass, run before the LLVM verifier. |
| Safety checks | One policy: overflow and bounds checks are on, and removed only where the compiler proves them unnecessary. |
| Concurrency | Async by default. `sync` is the explicit marker: an assertion that a function never suspends. A suspending call inside a `sync` function is a compile error. Structured concurrency is mandatory. |
| Permissions | Trust by default. Only fs is restricted: allow-list set at build time, constant paths checked at compile time, dynamic paths enforced by the kernel (Landlock on Linux). Near-zero runtime overhead. |
| Diagnostics | No JSON. One line per item: `file:line:col CODE message`. Duplicates are grouped, long explanations only on request. Tabular data uses a header row plus value rows. |
| Profiler | Built in, CLI based. Instrumented at the suspend and resume points the compiler already knows, so no interval is missed. Time is split into CPU, IO wait, scheduler wait, lock wait, with hardware counters and the critical path. |

## Non-goals (for now)

Bare-metal MCU targets, GC, ownership annotations, function multiversioning, JSON tool output, conformance to existing language standards, human-readable standard library internals.

## Three major steps

1. **Compiler spine.** Frontend, own checks, LLVM IR, verifier, ORC JIT, target-pinned builds, one-line diagnostics, artifact with target metadata.
   Done when a small program builds for an x86_64 and an aarch64 target, passes the verifier on both, and runs through ORC JIT.
2. **Runtime model.** Region inference with escape check, async by default with `sync` inference, structured concurrency, per-target executor, fs sandbox, module replacement.
   Done when a concurrent IO program runs with no leaked tasks or escaping references, and a module is replaced at a scope boundary while the process keeps running.
3. **SOTA-first library and measurement.** Built-in profiler and pipeline benchmark, first set of library functions, a naive reference implementation per function used as a test oracle with differential fuzzing.
   Done when every library function ships with an oracle, a benchmark, and a per-target performance record.

## Status

All three done criteria are met and covered by `cargo test`:

1. `examples/hello.xr` builds for `x86_64-unknown-linux-gnu`/`x86-64-v3` and `aarch64-unknown-linux-gnu`/`neoverse-n1`, passes the verifier on both, and runs through ORC JIT.
2. A concurrent program (100 tasks with sleeps) and an IO program run with the exit leak check at zero; escaping references are compile errors (E0601, E0602); a module is replaced at a spawn boundary while the process keeps running, and an interface change is refused (E0901).
3. Every library function (`sort sum count find edit_distance`) has a naive oracle, differential fuzzing over all variants, a benchmark against a baseline, and a per-target record (`perf/x86_64-pc-linux-gnu.sapphirerapids.tsv`) with a 15% regression gate.

| Item | State |
|---|---|
| Frontend, own checks, LLVM IR, verifier before and after O3 | done |
| Target-pinned builds, CPU/feature names and implied features from LLVM tables | done |
| exb artifact (multi-module) with target metadata, line tables and variable debug info | done |
| Verify + target match on the destination, gating `xir run` | done |
| ORC JIT, C ABI FFI, cached-objects mode, build cache for the edit loop | done |
| Region inference (frame, loop iteration, caller return region), escape check | done |
| Async by default with sync inference, `sync fn` assertion, stackless LLVM coroutines | done |
| Structured concurrency (`spawn`, `wait`, scope joins), executor, IO thread pool | done |
| fs sandbox: compile-time constant paths, run-time resolve + prefix check, Landlock on IO threads | done |
| Module replacement per module at spawn boundaries, generations unloaded when unused | done |
| Errors as values (`res[T]`, `?`), deterministic seeded scheduler with virtual time | done |
| Profiler (CPU, IO, sleep, scheduler, join waits, hw counters, critical path, region peaks), Perfetto trace | done |
| `xir bench` stage timings, `jit=cold/cached`, noise warning | done |
| Library with oracles, fuzzing, perf records, regression gate | done |
| aarch64 `neon` variants | compiled only on aarch64 hosts; untested here (x86_64 machine) |
| Hardware counters | wired via perf_event_open; this VM exposes no PMU, so `n/a` |

Measured here (shared 4-vCPU VM, noisy: run-to-run spread up to about 20%): `count` avx2 about 18x and `find` avx2 about 12x over a naive loop, `edit_distance` about 40x over Wagner-Fischer (bit-parallel), `sum` about 1.4x over a checked loop, `sort` about 2.3x over Rust's `sort_unstable` at 1M (parallel MSD radix on scoped threads; 1.3 to 3x across random, narrow-range, skewed, duplicate-heavy and presorted inputs at 1M to 10M; inputs under 128K use the std sort).

## Answers to the open questions

- Async call semantics: sequential-looking code. A call starts eagerly and is awaited in place; concurrency is explicit with `spawn`. This keeps side-effect order without effect tracking.
- Lowering: stackless LLVM switched-resume coroutines, confirmed. Frames come from the runtime; the promise holds the result.
- A library function may switch algorithms by input size internally (e.g. `sort` uses the std sort for small inputs and the run-merging sort for nearly sorted ones) or use worker threads inside one call; the result is defined by the oracle only.

## Detailed goals

- Deterministic, seeded scheduler in test mode so races are reproducible
- Async stack traces stitched across suspend points
- Errors as values, no exceptions
- C ABI FFI
- Fast incremental compile for the agent edit loop
- Per-iteration regions for loops, and peak memory per region in profiler output
- Benchmark output: `jit=cold/cached` field, target line, noise warning on high variance
- Trace export for humans (Perfetto, a web trace viewer)
- fs fallback on targets without Landlock: check at `open` only
- `--explain CODE` for long-form diagnostics
- Per-target regression gate when a library implementation is replaced (speed and oracle match)
