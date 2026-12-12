#!/usr/bin/env sh
# Build from this checkout with Cargo, or verify a prebuilt release without Cargo.
#
# Usage:
#   tools/install.sh                 # installs into cargo's bin directory (~/.cargo/bin)
#   tools/install.sh --root DIR      # installs into DIR/bin instead
#   tools/install.sh --force         # reinstall over an existing binary
#
# With Cargo, all arguments pass through to `cargo install`. Binary installs accept only --root.
set -eu

say() { printf 'install.sh: %s\n' "$*"; }
die() { printf 'install.sh: error: %s\n' "$*" >&2; exit 1; }

repo=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
crate="$repo/crates/shadowbook"

[ -f "$crate/Cargo.toml" ] || die "cannot find crates/shadowbook under $repo. Run this script from a Shadowbook checkout."

# Use the checkout version. Never fall through to a different release.
install_binary() {
    case "$(uname -m)" in
        x86_64|amd64) arch=x86_64 ;;
        arm64|aarch64) arch=aarch64 ;;
        *) die "No prebuilt binary for this architecture. Install Rust and retry." ;;
    esac
    case "$(uname -s)" in
        Darwin) target="$arch-apple-darwin" ;;
        Linux) target="$arch-unknown-linux-gnu" ;;
        *) die "No prebuilt binary for this OS. Install Rust and retry." ;;
    esac
    version=$(awk -F '"' '/^version = "/ {print $2; exit}' "$repo/Cargo.toml")
    [ -n "$version" ] || die "Cannot read the workspace version."
    asset="shadowbook-$target"
    url="https://github.com/DevSingh05/Shadowbook/releases/download/v$version"
    command -v curl >/dev/null || die "curl is required to download a release."
    if command -v sha256sum >/dev/null; then
        digest() { sha256sum "$1"; }
    elif command -v shasum >/dev/null; then
        digest() { shasum -a 256 "$1"; }
    else
        die "Install sha256sum or shasum to verify the release."
    fi
    [ ! -e "$bin" ] && [ ! -L "$bin" ] || die "$bin already exists. Choose a new --root."
    say "checking v$version for $target"
    sums=$(curl --proto '=https' --proto-redir '=https' -fsSL "$url/SHA256SUMS") ||
        die "Cannot fetch v$version. Check that this version is released, or install Cargo and retry."
    expected=$(printf '%s\n' "$sums" | awk -v name="$asset" '$2 == name {print $1}')
    [ "${#expected}" -eq 64 ] || die "Missing or ambiguous checksum for $asset."
    mkdir -p "$bindir"
    tmp=$(mktemp "$bindir/.shadowbook.XXXXXXXX")
    curl --proto '=https' --proto-redir '=https' -fsSL "$url/$asset" -o "$tmp" ||
        die "Download failed. Partial download at $tmp."
    actual=$(digest "$tmp")
    [ "${actual%% *}" = "$expected" ] || die "Checksum mismatch. Uninstalled file at $tmp."
    chmod 755 "$tmp"
    mv -n "$tmp" "$bin"
    [ ! -e "$tmp" ] || die "Destination changed. Verified binary kept at $tmp."
}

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

bin="$bindir/shadowbook"
if command -v cargo >/dev/null 2>&1; then
    say "using $(cargo --version)"
    say "building and installing from $crate (release build, a few minutes the first time)"
    if ! cargo install --locked --path "$crate" "$@"; then
        die "cargo install failed. See the output above."
    fi
else
    case "$#:${1-}" in
        0:|1:--root=?*|2:--root) ;;
        *) die "Without Cargo only --root DIR is supported." ;;
    esac
    [ "$#" -eq 0 ] || [ -n "$root" ] || die "--root requires a directory."
    install_binary
fi
[ -x "$bin" ] || die "cargo reported success but $bin is missing."

say "installed $("$bin" --version) at $bin"
case ":$PATH:" in
    *":$bindir:"*) ;;
    *) say "note: $bindir is not on your PATH. Add it, for example:
    export PATH=\"$bindir:\$PATH\"" ;;
esac
say "next: shadowbook serve    (then point your bot at http://127.0.0.1:3001)"
