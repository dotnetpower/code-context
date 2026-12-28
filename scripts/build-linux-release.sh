#!/usr/bin/env bash
# Build the portable Linux cctx archive for this machine's architecture in target/dist/.
# The build runs in a glibc 2.28 container, so it also starts on Ubuntu 20.04, Debian 10 and RHEL 8.
set -euo pipefail
cd "$(dirname "$0")/.."

arch="$(uname -m)"
name="cctx-linux-${arch}"
sysroot="$(rustc --print sysroot)"
registry="${CARGO_HOME:-$HOME/.cargo}/registry"
target="target/linux-release"

cargo fetch --locked
mkdir -p "$target" target/dist
docker run --rm --network none --user "$(id -u):$(id -g)" \
    -v "$PWD:/src" -w /src \
    -v "$sysroot:/rust:ro" -v "$registry:/cargo/registry" \
    -e HOME=/tmp -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR="/src/$target" \
    -e PATH="/rust/bin:/usr/local/bin:/usr/bin:/bin" \
    "quay.io/pypa/manylinux_2_28_${arch}" \
    cargo build --locked --offline --release

newest="$(objdump -T "$target/release/cctx" | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -n 1)"
if [[ "$(printf '%s\n' "$newest" GLIBC_2.28 | sort -V | tail -n 1)" != GLIBC_2.28 ]]; then
    printf 'cctx needs %s; expected GLIBC_2.28 or older\n' "$newest" >&2
    exit 1
fi
"$target/release/cctx" --version

tar -czf "target/dist/$name.tar.gz" --owner=0 --group=0 -C "$target/release" cctx -C "$PWD" LICENSE
(cd target/dist && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256" && cat "$name.tar.gz.sha256")
