#!/usr/bin/env bash
# Build a minimal Hummingbot checkout that can run the hyperliquid_perpetual connector, without
# conda. Usage: tools/compat/hummingbot/setup_hb.sh [DIR]   (default .research/hummingbot)
# Needs git, uv and a C++ compiler (Xcode command line tools on macOS).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
DIR="${1:-$HERE/../../../.research/hummingbot}"
COMMIT=3351ada   # the commit docs/spec/client-compat.md describes
mkdir -p "$DIR"
cd "$DIR"
[ -d hb ] || git clone -q --filter=blob:none https://github.com/hummingbot/hummingbot.git hb
git -C hb checkout -q "$COMMIT"
[ -d venv ] || uv venv -q venv --python 3.12
# Only what the connector, the core and the Cython build import. Hummingbot's full list
# (setup.py / setup/environment.yml) adds other exchanges' SDKs, TA-Lib, numba, etc.
uv pip install -q --python venv/bin/python cython numpy "setuptools==80.8.0" pandas \
  "aiohttp>=3.8.5,<3.14" eth-account msgpack pydantic bidict cachetools ujson sqlalchemy \
  ruamel.yaml "async-timeout>=4.0.2,<5" prompt_toolkit "tabulate==0.9.0" psutil requests \
  "urllib3<2" six base58 scipy pyjwt cryptography aioprocessing objgraph pyperclip typer tqdm \
  pyyaml web3
(cd hb && ../venv/bin/python setup.py build_ext --inplace > ../build.log 2>&1)
# Optional: the env-var URL override, for the CLI or anything else that builds the connector
# itself. hb_connector_flow.py does not need it (it overrides the constants in memory).
if git -C hb apply --check "$HERE/hummingbot-hyperliquid-url.patch" 2>/dev/null; then
  git -C hb apply "$HERE/hummingbot-hyperliquid-url.patch"
fi
echo "ready: HB_DIR=$DIR/hb  python=$DIR/venv/bin/python"
