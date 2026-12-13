# Xir

Agent-first systems language, one thin step above LLVM IR. Sources are `.xr`, the build artifact is `.exb`.

The reference lives in the compiler and is tested against it:

```bash
xir help          # commands and topics
xir help start    # first program and the edit loop
xir help all      # the whole reference
xir help E0601    # any diagnostic code
```

## Build

Needs Rust (edition 2024) and LLVM 18 with `llvm-config` on `PATH` (shared `libLLVM`). On NixOS: `nix develop`.

```bash
cargo build --release
cargo test --release
```

`scripts/test-aarch64.sh` cross-builds and runs the whole suite for aarch64 under qemu-user.
