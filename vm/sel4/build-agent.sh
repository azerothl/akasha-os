#!/usr/bin/env bash
# Build the standalone seL4 agent image. No host model, provider or root access.
set -euo pipefail
cd "$(dirname "$0")"
sdk="${MICROKIT_SDK:-$PWD/sdk/microkit-sdk-2.3.0}"
if [[ ! -x "$sdk/bin/microkit" || "$(cat "$sdk/VERSION")" != 2.3.0 ]]; then
    echo "Expected Microkit 2.3.0. Run vm/sel4/bootstrap.sh first." >&2
    exit 1
fi
root="$(cd ../.. && pwd)"
export CARGO_TARGET_DIR="$root/target"
# Keep local Cargo registry paths out of panic messages in the VM image.
registry="${CARGO_HOME:-$HOME/.cargo}/registry"
flags="${CARGO_TARGET_AARCH64_UNKNOWN_NONE_RUSTFLAGS:-}"
export CARGO_TARGET_AARCH64_UNKNOWN_NONE_RUSTFLAGS="$flags --remap-path-prefix=$registry=/cargo/registry"
cargo rustc --manifest-path "$root/Cargo.toml" --locked -p aos-sel4-capkd \
    --release --target aarch64-unknown-none --crate-type staticlib -- -C panic=abort
case "$*" in
    "") dir=build/agent; negative=0 ;;
    --negative-control) dir=build/agent-fault; negative=1 ;;
    *) echo "usage: $0 [--negative-control]" >&2; exit 2 ;;
esac
mkdir -p "$dir"
make BUILD_DIR="$PWD/$dir" NEGATIVE_CONTROL="$negative" MICROKIT_SDK="$sdk" \
    MICROKIT_BOARD=qemu_virt_aarch64 MICROKIT_CONFIG=release LLVM=True PROFILE=agent
