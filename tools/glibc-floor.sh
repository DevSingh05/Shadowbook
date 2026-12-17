#!/usr/bin/env bash
# Fails when a Linux binary needs a newer glibc than the floor the project states (2.28):
#   tools/glibc-floor.sh BINARY... [--max 2.28]
# Prints the newest GLIBC_x.y symbol version each binary asks for. The release workflow
# runs it on both Linux binaries, so the floor cannot rise without someone changing the
# number here and in the docs (README "Install and run", docs/quickstart/pytest.md).
# Reads the ELF file directly (packaging/pypi/make_wheels.py, the function that also picks
# the wheel's manylinux tag); needs python3, runs on any OS.
set -euo pipefail
cd_to=$(cd "$(dirname "$0")/.." && pwd)
max=2.28
files=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --max) max=${2:?--max needs a version}; shift 2 ;;
    *) files+=("$1"); shift ;;
  esac
done
[[ ${#files[@]} -gt 0 ]] || { echo "usage: tools/glibc-floor.sh BINARY... [--max 2.28]" >&2; exit 2; }
exec python3 - "$cd_to/packaging/pypi" "$max" "${files[@]}" <<'PY'
import sys
from pathlib import Path

sys.path.insert(0, sys.argv[1])
from make_wheels import glibc_needed

limit = tuple(int(part) for part in sys.argv[2].split("."))
failed = False
for name in sys.argv[3:]:
    needed = glibc_needed(Path(name).read_bytes())
    ok = needed <= limit
    failed |= not ok
    verdict = "ok" if ok else f"TOO NEW: the floor is {sys.argv[2]}"
    print(f"{name}: needs glibc {needed[0]}.{needed[1]} ({verdict})")
sys.exit(1 if failed else 0)
PY
