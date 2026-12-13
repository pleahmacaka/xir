#!/usr/bin/env bash
# Cross-builds xir for aarch64 Linux and runs the whole test suite under qemu-user.
# Needs: rustup target aarch64-unknown-linux-gnu, aarch64-linux-gnu-gcc, qemu-user with
# qemu-aarch64 registered in binfmt_misc (xir re-executes itself, e.g. in `xir bench`),
# arm64 libc in /usr/aarch64-linux-gnu, and an arm64 libLLVM 18 directory:
#   XIR_A64_LLVM=/path/with/libLLVM.so.1 scripts/test-aarch64.sh
set -euo pipefail
cd "$(dirname "$0")/.."
llvm=${XIR_A64_LLVM:?set XIR_A64_LLVM to the directory holding the arm64 libLLVM.so.1}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/bin" "$work/lib"
# llvm-sys reads the host llvm-config; point its library directory at the arm64 copy
cat > "$work/bin/llvm-config" <<EOS
#!/bin/sh
llvm-config "\$@" | sed "s#\$(llvm-config --libdir)#$work/lib#g"
EOS
chmod +x "$work/bin/llvm-config"
ln -s "$llvm/libLLVM.so.1" "$work/lib/libLLVM-18.so"
ln -s "$llvm/libLLVM.so.1" "$work/lib/libLLVM.so.18.1"
ln -s /usr/aarch64-linux-gnu/lib/libstdc++.so.6 "$work/lib/libstdc++.so" 2>/dev/null ||
  ln -s /usr/lib/aarch64-linux-gnu/libstdc++.so.6 "$work/lib/libstdc++.so"
export LLVM_SYS_180_PREFIX=$work
export CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-Wl,-rpath-link,/usr/lib/aarch64-linux-gnu -C link-arg=-Wl,-rpath-link,$work/lib"
[ -e /proc/sys/fs/binfmt_misc/qemu-aarch64 ] || {
  echo "qemu-aarch64 is not registered in binfmt_misc" >&2
  exit 1
}
export QEMU_LD_PREFIX=/usr/aarch64-linux-gnu
export LD_LIBRARY_PATH=$work/lib
export XIR_CACHE_DIR=$work/cache
cargo test --release --target aarch64-unknown-linux-gnu "$@"
