#!/bin/sh
# The kernel for 64-bit ARM. `core` is compiled along with it, without the
# vector registers (kernel/.cargo/config.toml).
cd "$(dirname "$0")/../kernel" || exit 1
export RUSTC_BOOTSTRAP=1
exec cargo build --release -Zbuild-std=core,alloc,compiler_builtins -Zbuild-std-features=compiler-builtins-mem --target aarch64-unknown-none-softfloat "$@"
