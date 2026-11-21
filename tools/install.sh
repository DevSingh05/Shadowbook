#!/usr/bin/env sh
# Build Shadowbook from this checkout and install the `shadowbook` binary with cargo.
#
# Usage:
#   tools/install.sh                 # installs into cargo's bin directory (~/.cargo/bin)
#   tools/install.sh --root DIR      # installs into DIR/bin instead
#   tools/install.sh --force         # reinstall over an existing binary
#
# Any other arguments are passed to `cargo install` unchanged. CARGO_HOME is honoured.
set -eu

say() { printf 'install.sh: %s\n' "$*"; }
die() { printf 'install.sh: error: %s\n' "$*" >&2; exit 1; }

repo=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
crate="$repo/crates/shadowbook"

[ -f "$crate/Cargo.toml" ] || die "cannot find crates/shadowbook under $repo. Run this script from a Shadowbook checkout."

if ! command -v cargo >/dev/null 2>&1; then
    die "cargo was not found on PATH.
  Shadowbook is built from source with Rust (stable). Install it with rustup:
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  then open a new shell (or run: . \"\$HOME/.cargo/env\") and run this script again."
fi

say "using $(cargo --version)"

# Work out where the binary will land, to print it at the end.
root=""
prev=""
for arg in "$@"; do
    case "$arg" in
        --root=*) root=${arg#--root=} ;;
    esac
    [ "$prev" = "--root" ] && root=$arg
    prev=$arg
done
if [ -n "$root" ]; then
    # cargo resolves a relative --root against the current directory; print it absolute.
    case "$root" in
        /*) ;;
        *) root="$(pwd)/$root" ;;
    esac
    bindir="$root/bin"
else
    bindir="${CARGO_HOME:-$HOME/.cargo}/bin"
fi

say "building and installing from $crate (release build, a few minutes the first time)"
if ! cargo install --locked --path "$crate" "$@"; then
    die "cargo install failed; the output above says why. If it complains that the binary is already installed, rerun with --force."
fi

bin="$bindir/shadowbook"
[ -x "$bin" ] || die "cargo reported success but $bin is missing."

say "installed $("$bin" --version) at $bin"
case ":$PATH:" in
    *":$bindir:"*) ;;
    *) say "note: $bindir is not on your PATH. Add it, for example:
    export PATH=\"$bindir:\$PATH\"" ;;
esac
say "next: shadowbook serve    (then point your bot at http://127.0.0.1:3001)"
