#!/usr/bin/env bash
# Install Freqtrade in a venv and run ft_flow.py against a running Shadowbook.
#
#   shadowbook serve --default-source mainnet            # in another terminal
#   tools/compat/freqtrade/run.sh [WORKDIR] [ft_flow.py options...]
#
# WORKDIR (default .research/freqtrade) gets the venv, the generated config, the trade
# database and freqtrade.log. Options after it go to ft_flow.py, e.g.
#   --base-url http://127.0.0.1:3001 --strategy-minutes 8 --funding
# Needs Python 3.11 or newer (PYTHON=python3.12 to pick one).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
DIR="${1:-$HERE/../../../.research/freqtrade}"
[ $# -gt 0 ] && shift
FREQTRADE_VERSION="${FREQTRADE_VERSION:-2026.11}"   # the version docs/compat/freqtrade.md was run with
mkdir -p "$DIR"
DIR="$(cd "$DIR" && pwd)"
if [ ! -x "$DIR/venv/bin/freqtrade" ]; then
  "${PYTHON:-python3}" -m venv "$DIR/venv"
  "$DIR/venv/bin/pip" install -q --upgrade pip
  "$DIR/venv/bin/pip" install -q "freqtrade==$FREQTRADE_VERSION" eth-account
fi
exec "$DIR/venv/bin/python" "$HERE/ft_flow.py" --freqtrade "$DIR/venv/bin/freqtrade" \
  --workdir "$DIR/run-$(date +%Y%m%d-%H%M%S)" "$@"
