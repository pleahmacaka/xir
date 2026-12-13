# Xir

Agent-first systems language, one thin step above LLVM IR. Source files are `.xr`; the build artifact is `.exb` (execution binary). See [PLAN.md](PLAN.md) for the design.

Status: **Step 1 (compiler spine) done.** Runtime model (regions, async, fs sandbox) and the SOTA library are not started.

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
xir run <file.exb>                                    verify + target match, then ORC JIT
xir run <file.xr> --target host                       build in memory, same gate, then JIT
xir ir <file.exb>                                     print the IR inside
xir --explain <CODE>                                  long form of a diagnostic
```

Every build names its target. `host` resolves to concrete triple, CPU and features at build time. Supported: x86_64 and aarch64 Linux. CPU and feature names are validated against LLVM's own tables (`scripts/gen-cpus.sh` regenerates them).

## Language (Step 1 subset)

```
ext fn putchar(c: i32) -> i32          // C ABI import

fn sum(n: i64) -> i64 {
  let mut acc = 0
  let mut i = 0
  while i < n {
    acc += i
    i += 1
  }
  ret acc
}

fn main() -> i32 {                     // or fn main(); i32 is the exit code
  let a = [1, 2, 3]                    // [i64; 3]
  let g = [[0u8; 4]; 2]
  if a[0] == 1 && sum(3) == 3 { putchar(89) } else { putchar(78) }
  putchar(10)
  ret 0
}
```

- Types: `i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 bool [T; N]`. No implicit conversions; `as` converts.
- Statements end at newline or `;`. `else` goes on the same line as `}`.
- Literals take their type from context, default `i64`/`f64`; suffixes `10u8`, `1.5f32`.
- Arrays live in local variables (no array params or returns yet).
- Errors as values, no exceptions: every function is `nounwind`.

Safety policy, always on: integer overflow, division by zero, `MIN / -1`, shift amount, lossy `as` and array bounds are checked. LLVM removes the checks it can prove unnecessary (see `xir ir`).

## Diagnostics

One line per item, duplicates grouped:

```
src/a.xr:12:5 E0214 expression result is unused (+1 more at 17:5)
src/a.xr:3:13 R0001 integer overflow          runtime trap, exit 101
```

`E0xxx` frontend, `E03xx` target, `E04xx` artifact, `E05xx` JIT, `R000x` runtime traps.

## exb artifact

Text header, blank line, optimized LLVM bitcode with debug info:

```
XIRB 1
triple=x86_64-unknown-linux-gnu
cpu=x86-64-v3
features=
fs=/var/data
source=examples/hello.xr
bitcode=6416
```

`verify` checks: LLVM verifier, header vs IR (`triple`, per-function `target-cpu`), and that the destination can run it (same arch/OS/env; same CPU, or a baseline level such as `x86-64-v3` whose features the destination has).
