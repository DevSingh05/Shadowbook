#!/usr/bin/env bash
# Packs the MCP bundle (.mcpb, a zip) from the release binaries:
#   tools/mcpb.sh VERSION DIST_DIR [OUT_DIR]
# DIST_DIR holds shadowbook-<target> for the four release targets (the release assets).
# Prints the bundle's path and SHA-256 (server.json's fileSha256).
# SB_MCPB_ALLOW_MISSING=1 packs whatever targets are present (local testing only).
set -euo pipefail
cd "$(dirname "$0")/.."
version=${1:?usage: tools/mcpb.sh VERSION DIST_DIR [OUT_DIR]}
dist=${2:?usage: tools/mcpb.sh VERSION DIST_DIR [OUT_DIR]}
out=${3:-dist}
targets=(aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/server/bin" "$out"
found=0
for t in "${targets[@]}"; do
  if [[ -f "$dist/shadowbook-$t" ]]; then
    install -m 0755 "$dist/shadowbook-$t" "$stage/server/bin/shadowbook-$t"
    found=$((found + 1))
  elif [[ "${SB_MCPB_ALLOW_MISSING:-}" != 1 ]]; then
    echo "missing $dist/shadowbook-$t" >&2
    exit 1
  fi
done
[[ $found -gt 0 ]] || { echo "no binaries in $dist" >&2; exit 1; }
install -m 0755 packaging/mcpb/server/shadowbook-mcp "$stage/server/shadowbook-mcp"
python3 - "$version" packaging/mcpb/manifest.json "$stage/manifest.json" <<'PY'
import json, sys
version, src, dst = sys.argv[1:]
m = json.load(open(src))
m["version"] = version
json.dump(m, open(dst, "w"), indent=2, ensure_ascii=False)
PY
bundle="$(cd "$out" && pwd)/shadowbook-$version.mcpb"
rm -f "$bundle"
(cd "$stage" && zip -X -q -r "$bundle" manifest.json server)
sha=$(shasum -a 256 "$bundle" | cut -d' ' -f1)
echo "$bundle"
echo "fileSha256 $sha"
