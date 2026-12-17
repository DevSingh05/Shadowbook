#!/usr/bin/env bash
# Builds the PyPI wheels (one per release target, each holding that target's binary):
#   tools/pypi.sh VERSION DIST_DIR [OUT_DIR]
# DIST_DIR holds shadowbook-<target> for the four release targets (the release assets).
# Prints each wheel's path and SHA-256. Uploads nothing; see docs/release.md, "PyPI".
# SB_PYPI_ALLOW_MISSING=1 builds whatever targets are present (local testing, CI).
set -euo pipefail
cd "$(dirname "$0")/.."
version=${1:?usage: tools/pypi.sh VERSION DIST_DIR [OUT_DIR]}
dist=${2:?usage: tools/pypi.sh VERSION DIST_DIR [OUT_DIR]}
out=${3:-dist}
flags=()
[[ "${SB_PYPI_ALLOW_MISSING:-}" == 1 ]] && flags+=(--allow-missing)
exec python3 packaging/pypi/make_wheels.py "$version" "$dist" "$out" ${flags[@]+"${flags[@]}"}
