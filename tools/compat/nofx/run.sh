#!/usr/bin/env bash
# nofx against Shadowbook, end to end. See docs/compat/nofx.md.
#
#   tools/compat/nofx/run.sh build   clone nofx at the tested commit, apply the URL patch, build the backend image
#   tools/compat/nofx/run.sh up      start the containers (Shadowbook must already run on 127.0.0.1:3001)
#   tools/compat/nofx/run.sh setup   generate creds if missing, fund the paper account, configure nofx, start the trader
#   tools/compat/nofx/run.sh down    stop the containers (docker compose down; images are kept)
#
# Work files (nofx source, .env with generated secrets, credentials, sqlite DB,
# captures) live in $NOFX_WORKDIR, default .research/nofx (gitignored).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/../../.." && pwd)"
export NOFX_WORKDIR="${NOFX_WORKDIR:-$ROOT/.research/nofx}"
NOFX_COMMIT="${NOFX_COMMIT:-65e9037b}"
IMAGE="${NOFX_BACKEND_IMAGE:-shadowbook-compat/nofx-backend:65e9037-sburl}"
SB="${SHADOWBOOK_URL:-http://127.0.0.1:3001}"
mkdir -p "$NOFX_WORKDIR"/{data,capture}

case "${1:-}" in
  build)
    if [ ! -d "$NOFX_WORKDIR/src/.git" ]; then
      git clone https://github.com/NoFxAiOS/nofx.git "$NOFX_WORKDIR/src"
    fi
    git -C "$NOFX_WORKDIR/src" checkout -q "$NOFX_COMMIT"
    if ! git -C "$NOFX_WORKDIR/src" diff --quiet; then
      echo "nofx tree already modified; assuming the patch is applied"
    else
      git -C "$NOFX_WORKDIR/src" apply "$HERE/nofx-hyperliquid-url.patch"
    fi
    docker build -f "$NOFX_WORKDIR/src/docker/Dockerfile.backend" -t "$IMAGE" "$NOFX_WORKDIR/src"
    ;;
  up)
    if [ ! -f "$NOFX_WORKDIR/.env" ]; then
      ( umask 077; python3 - "$NOFX_WORKDIR/.env" <<'EOF'
import base64, os, secrets, subprocess, sys
rsa = subprocess.run(["openssl", "genrsa", "2048"], capture_output=True, text=True, check=True).stdout.strip()
if "BEGIN PRIVATE KEY" in rsa:
    rsa = subprocess.run(["openssl", "rsa", "-traditional"], input=rsa, capture_output=True, text=True, check=True).stdout.strip()
open(sys.argv[1], "w").write(
    "JWT_SECRET=%s\nDATA_ENCRYPTION_KEY=%s\nRSA_PRIVATE_KEY=%s\nTRANSPORT_ENCRYPTION=false\n"
    "DB_TYPE=sqlite\nDB_PATH=data/data.db\nNOFX_HYPERLIQUID_API_URL=http://hlproxy:3001\n"
    % (secrets.token_hex(32), base64.b64encode(os.urandom(32)).decode(), rsa.replace("\n", "\\n")))
EOF
      )
    fi
    curl -fsS "$SB/shadowbook/health" >/dev/null || { echo "Shadowbook is not answering at $SB"; exit 1; }
    (cd "$HERE" && docker compose -p sbnofx up -d)
    echo "nofx UI: http://127.0.0.1:${NOFX_FRONTEND_PORT:-13000}  API: http://127.0.0.1:${NOFX_BACKEND_PORT:-18080}/api"
    ;;
  setup)
    CREDS="$NOFX_WORKDIR/credentials.json"
    GEN=""; [ -f "$CREDS" ] || GEN="--generate"
    if [ -n "$GEN" ]; then python3 "$HERE/setup_nofx.py" --creds "$CREDS" --generate >/dev/null 2>&1 || true; fi
    ADDR="$(python3 -c "import json,sys;print(json.load(open(sys.argv[1]))['hl_address'])" "$CREDS")"
    # nofx reads the balance before it ever signs, so Shadowbook's auto-create never fires: create it here.
    curl -fsS -XPOST "$SB/shadowbook/accounts" -H 'content-type: application/json' -d "{\"address\":\"$ADDR\"}"; echo
    python3 "$HERE/setup_nofx.py" --creds "$CREDS" --start
    ;;
  down)
    (cd "$HERE" && docker compose -p sbnofx down)
    ;;
  *)
    sed -n 2,11p "$0"; exit 1;;
esac
