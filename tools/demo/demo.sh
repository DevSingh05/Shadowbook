#!/usr/bin/env bash
# The Shadowbook demo in short commands.
#
#   tools/demo/demo.sh start     server, demo bot, web dashboard and the terminal dashboard
#   tools/demo/demo.sh tui       the terminal dashboard on the live server
#   tools/demo/demo.sh scope     the built-in telemetry TUI, following the live session
#   tools/demo/demo.sh replay    re-run the recorded session, check it is deterministic, print the report
#   tools/demo/demo.sh backtest  a repeatable backtest on the strategy clock, then the report
#                                (demo.sh backtest 40 for real-time pacing at 40x)
#   tools/demo/demo.sh recorded  a second server playing a recorded market, a bot on it, the terminal dashboard
#   tools/demo/demo.sh stop      stop everything the demo started
#
# `start` and `recorded` open Terminal windows on macOS, use tmux elsewhere when available,
# or print the commands. The bot needs the official SDK: pip install hyperliquid-python-sdk
# (set SB_PYTHON to the interpreter that has it).
set -u
R="$(cd "$(dirname "$0")/../.." && pwd)"
D="$R/tools/demo"
BIN="$R/target/release/shadowbook"
LIVE=http://127.0.0.1:3001
REC=http://127.0.0.1:3002
BT=http://127.0.0.1:3003
FIXTURE=fixtures/ws/BTC.all.jsonl

if [ -n "${SB_PYTHON:-}" ]; then PY="$SB_PYTHON"
elif [ -x "$R/.research/e2e/venv/bin/python" ]; then PY="$R/.research/e2e/venv/bin/python"
else PY=python3; fi

build() { (cd "$R" && cargo build --locked --release -p shadowbook); }
wait_for() { for _ in $(seq 1 100); do curl -s -m 1 "$1/shadowbook/health" >/dev/null && return 0; sleep 0.2; done; echo "no server at $1" >&2; return 1; }
tui() {  # $1 = server URL
  cd "$R/tools/json-render-tui" || exit 1
  [ -d node_modules ] || npm ci --ignore-scripts || exit 1
  SB_URL="$1" npm start --silent
}
# Open one window per process. Only attach to a session created by this invocation.
SESSION="shadowbook-$$"
TMUX_STARTED=0
windows() {
  if [ "$(uname)" = Darwin ] && command -v osascript >/dev/null; then
    for cmd in "$@"; do
      osascript -e 'on run argv' -e 'tell application "Terminal" to do script (item 1 of argv)' -e 'end run' "$cmd" >/dev/null
      sleep 1.5
    done
  elif command -v tmux >/dev/null; then
    for cmd in "$@"; do
      if [ "$TMUX_STARTED" = 0 ]; then
        tmux new-session -d -s "$SESSION" "$cmd" || return 1
        TMUX_STARTED=1
        echo "Open the demo with: tmux attach -t $SESSION"
      else
        tmux new-window -d -t "$SESSION:" "$cmd" || return 1
      fi
    done
  else
    echo "Run each of these in its own terminal:"; printf '  %s\n' "$@"
  fi
}
stop_recorded() {
  pkill -INT -f "demo_bot.py --base-url $REC" 2>/dev/null
  pkill -INT -f "shadowbook serve --replay.*127.0.0.1:3002" 2>/dev/null
  for _ in $(seq 1 50); do pgrep -f "shadowbook serve --replay.*127.0.0.1:3002" >/dev/null || break; sleep 0.1; done
}
latest_recording() { ls -dt "${TMPDIR:-/tmp}"/shadowbook-demo-*/recordings 2>/dev/null | head -1; }

case "${1:-}" in
  start)
    build || exit 1
    DATA="${TMPDIR:-/tmp}/shadowbook-demo-$(date +%Y%m%d-%H%M%S)"
    windows "cd '$R' && '$BIN' serve --no-rate-limit --data-dir '$DATA'"
    wait_for "$LIVE" || exit 1
    windows \
      "cd '$D/dashboard' && python3 -m http.server 8077 --bind 127.0.0.1" \
      "cd '$D' && '$PY' demo_bot.py --minutes 60" \
      "'$D/demo.sh' tui"
    if command -v open >/dev/null; then sleep 2; open http://127.0.0.1:8077/; else echo "web dashboard: http://127.0.0.1:8077/"; fi ;;
  tui)
    tui "$LIVE" ;;
  scope)
    build || exit 1
    cd "$R" && "$BIN" scope --live ;;
  replay)
    build || exit 1
    DIR=$(latest_recording)
    [ -z "$DIR" ] && { echo "no demo recording found; run '$0 start' first"; exit 1; }
    cd "$R" || exit 1
    echo "\$ shadowbook replay latest"; "$BIN" replay latest --dir "$DIR"
    echo; echo "\$ shadowbook report latest"; "$BIN" report latest --dir "$DIR" ;;
  backtest)
    build || exit 1
    PACE=(--replay-pace strategy)
    DRIVER=(--strategy-clock)
    MODE="on the strategy clock"
    if [ -n "${2:-}" ]; then
      PACE=(--replay-pace recorded --replay-speed "$2")
      DRIVER=(--until-feed-ends)
      MODE="at ${2}x"
    fi
    OUT=$(mktemp -d "${TMPDIR:-/tmp}/shadowbook-backtest-XXXXXX")
    if curl -s -m 1 "$BT/shadowbook/health" >/dev/null; then
      echo "Port 3003 is already in use. Leaving the existing server alone." >&2
      exit 1
    fi
    cd "$R" || exit 1
    echo "backtest: demo market-making bot vs $FIXTURE (3m10s of real BTC order book) $MODE"
    "$BIN" serve --replay "$FIXTURE" "${PACE[@]}" \
      --no-rate-limit --listen 127.0.0.1:3003 --record "$OUT/rec" >"$OUT/server.log" 2>&1 &
    SRV=$!
    trap 'kill -TERM "$SRV" 2>/dev/null; wait "$SRV" 2>/dev/null' EXIT
    wait_for "$BT" && kill -0 "$SRV" || exit 1
    T0=$(date +%s)
    (cd "$D" && "$PY" demo_bot.py --base-url "$BT" --coins BTC --sleep 0 "${DRIVER[@]}" --quiet --minutes 10) || exit 1
    T1=$(date +%s)
    kill -TERM "$SRV" && wait "$SRV" || exit 1
    trap - EXIT
    echo "  190 s of market in $((T1 - T0)) s"; echo
    echo "  recordings: $OUT/rec"
    "$BIN" report latest --dir "$OUT/rec"
    echo; "$BIN" replay latest --dir "$OUT/rec" | grep -E "steps|result" ;;
  recorded)
    build || exit 1
    stop_recorded
    windows "cd '$R' && '$BIN' serve --replay $FIXTURE --replay-pace recorded --replay-speed 0.5 --no-rate-limit --listen 127.0.0.1:3002"
    wait_for "$REC" || exit 1
    windows "cd '$D' && '$PY' demo_bot.py --base-url $REC --coins BTC --minutes 6"
    tui "$REC" ;;
  stop)
    stop_recorded
    pkill -INT -f "demo_bot.py" 2>/dev/null
    pkill -INT -f "node app.ts" 2>/dev/null
    pkill -INT -f "shadowbook scope --live" 2>/dev/null
    sleep 1
    pkill -INT -f "shadowbook serve" 2>/dev/null
    pkill -INT -f "http.server 8077" 2>/dev/null
    echo "demo stopped" ;;
  *)
    sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//' ;;
esac
