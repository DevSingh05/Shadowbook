#!/usr/bin/env bash
# Builds the Linux release binary for this machine's architecture against glibc 2.28, so it
# runs on Ubuntu 20.04+, Debian 10+ and RHEL 8+ and not only on the distro that built it:
#   tools/linux-build.sh OUT_DIR
# Writes OUT_DIR/shadowbook-<arch>-unknown-linux-gnu and checks its glibc floor.
#
# The build runs in the manylinux_2_28 image (AlmaLinux 8, glibc 2.28, a current GCC) with
# stable Rust from rustup. release.yml uses this script for both Linux targets, each on a
# runner of its own architecture; it also runs on a Mac with Docker. Needs Docker.
#
# The toolchain, the registry and the target directory live in a Docker volume
# (SB_LINUX_BUILD_CACHE, default shadowbook-linux-build-<arch>), not in the checkout.
# SB_LINUX_BUILD_PLATFORM=linux/amd64 (or linux/arm64) builds the other architecture under
# emulation (slow; for local checks).
set -euo pipefail
cd "$(dirname "$0")/.."
out=${1:?usage: tools/linux-build.sh OUT_DIR}
platform=${SB_LINUX_BUILD_PLATFORM:-}
case "${platform:-$(uname -m)}" in
  linux/amd64 | x86_64 | amd64) arch=x86_64 platform=linux/amd64 ;;
  linux/arm64 | aarch64 | arm64) arch=aarch64 platform=linux/arm64 ;;
  *) echo "linux-build.sh: no Linux target for ${platform:-$(uname -m)}" >&2; exit 1 ;;
esac
target=$arch-unknown-linux-gnu
image=quay.io/pypa/manylinux_2_28_$arch
cache=${SB_LINUX_BUILD_CACHE:-shadowbook-linux-build-$arch}
mkdir -p "$out"
out=$(cd "$out" && pwd)

# The checkout is mounted read-only; the binary is the only thing written to the host.
docker run --rm --platform "$platform" \
  -v "$PWD":/src:ro -v "$cache":/cache -v "$out":/out \
  -e TARGET="$target" -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
  -e CARGO_HOME=/cache/cargo -e RUSTUP_HOME=/cache/rustup -e CARGO_TARGET_DIR=/cache/target \
  -e CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-auto}" \
  "$image" bash -euo pipefail -c '
    export PATH="$CARGO_HOME/bin:$PATH"
    if ! command -v rustup >/dev/null; then
      curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs |
        sh -s -- -y --profile minimal --default-toolchain stable --no-modify-path
    else
      rustup update stable --no-self-update
    fi
    rustc -vV | grep -Fx "host: $TARGET"
    ldd --version | sed -n 1p   # not `head -1`: it closes the pipe early and pipefail turns that into exit 141
    cd /src
    cargo build --release --locked -p shadowbook
    install -m 0755 -o "$HOST_UID" -g "$HOST_GID" /cache/target/release/shadowbook "/out/shadowbook-$TARGET"
  '
tools/glibc-floor.sh "$out/shadowbook-$target"
echo "$out/shadowbook-$target"
