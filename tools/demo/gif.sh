#!/usr/bin/env bash
# Renders docs/img/demo.gif offline: the bundled BTC recording replayed on :3001, the terminal
# dashboard on top, the README's Python snippet below, one market buy landing as a fill.
# Needs vhs (with ttyd and ffmpeg), node with tools/json-render-tui installed (npm ci), and a
# Python with hyperliquid-python-sdk (SB_PYTHON, as in demo.sh).
set -euo pipefail
R="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$R"
BIN="$R/target/release/shadowbook"
if [ -n "${SB_PYTHON:-}" ]; then PY="$SB_PYTHON"
elif [ -x "$R/.research/e2e/venv/bin/python" ]; then PY="$R/.research/e2e/venv/bin/python"
else PY="$(command -v python3)"; fi
"$PY" -c "import hyperliquid" || { echo "set SB_PYTHON to a python with hyperliquid-python-sdk" >&2; exit 1; }
for t in vhs ffmpeg node; do command -v $t >/dev/null || { echo "missing $t" >&2; exit 1; }; done
[ -d tools/json-render-tui/node_modules ] || (cd tools/json-render-tui && npm ci --ignore-scripts)
cargo build --locked --release -p shadowbook
if curl -s -m 1 http://127.0.0.1:3001/shadowbook/health >/dev/null; then
  echo "port 3001 is in use; stop that server first" >&2; exit 1
fi
OUT=$(mktemp -d "${TMPDIR:-/tmp}/shadowbook-gif-XXXXXX")
"$BIN" serve --replay fixtures/ws/BTC.all.jsonl --replay-pace recorded --no-rate-limit \
  --no-persist --no-record >"$OUT/server.log" 2>&1 &
SRV=$!
trap 'kill -TERM "$SRV" 2>/dev/null; wait "$SRV" 2>/dev/null || true' EXIT
for _ in $(seq 1 100); do curl -s -m 1 http://127.0.0.1:3001/shadowbook/health >/dev/null && break; sleep 0.2; done
PYBIN="$(dirname "$PY")"
for t in dashboard bot; do
  sed -e "s|{{OUT}}|$OUT|g" -e "s|{{PYBIN}}|$PYBIN|g" "tools/demo/gif/$t.tape" >"$OUT/$t.tape"
done
vhs -q "$OUT/dashboard.tape" & A=$!
vhs -q "$OUT/bot.tape" & B=$!
wait $A $B
# Both tapes start together; the shorter one is padded with its last frame.
ffmpeg -loglevel error -y -i "$OUT/dashboard.mp4" -i "$OUT/bot.mp4" -filter_complex \
  "[1:v]tpad=stop_mode=clone:stop_duration=10[b];[0:v][b]vstack=shortest=1,fps=10,scale=1120:-1:flags=lanczos,split[s0][s1];[s0]palettegen=max_colors=96:stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=4:diff_mode=rectangle" \
  docs/img/demo.gif
ls -la docs/img/demo.gif
