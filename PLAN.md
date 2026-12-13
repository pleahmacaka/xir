# Xir: Agent-First Systems Language

One-page plan. Status: Step 1 done, Step 2 next.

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

## Step 1 status

Done criterion met: `examples/hello.xr` builds for `x86_64-unknown-linux-gnu`/`x86-64-v3` and `aarch64-unknown-linux-gnu`/`neoverse-n1`, both pass the verifier, and it runs through ORC JIT (covered by `cargo test`).

| Item | State |
|---|---|
| Frontend (lexer, parser, `.xr`) | done |
| Own checks (types, mutability, missing return, loop control, literal ranges, constant bounds) | done |
| LLVM IR lowering, verifier before and after O3 | done |
| Target-pinned builds, CPU/feature names validated against LLVM tables | done |
| exb artifact with target metadata and debug info (line tables) | done |
| Verify + target match on the destination (`xir verify`, also gating `xir run`) | done |
| ORC JIT execution, C ABI FFI to process symbols | done |
| One-line grouped diagnostics, `--explain` | done |
| Safety checks (overflow, div, shift, cast, bounds) with LLVM removing proven ones | done |
| Cached-objects execution mode | not started |
| Variable-level debug info (only line tables now) | not started |
| Feature check for named CPUs (now: CPU name equality, or baseline level + host features) | limited by the LLVM C API |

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

## Open questions

- Async call semantics: sequential-looking code with implicit suspension, or dataflow style where calls start eagerly and are awaited at first use (requires effect tracking to keep side-effect order)
- Stackless LLVM coroutines are assumed for the async lowering; confirm
- Whether a library function may switch algorithms internally by input size, invisible to the caller
