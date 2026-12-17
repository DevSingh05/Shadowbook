#!/usr/bin/env bash
# Renders docs/img/social-preview.png (1280x640, GitHub's social preview size) from
# tools/demo/social-preview.html with headless Chrome. Offline.
set -euo pipefail
R="$(cd "$(dirname "$0")/../.." && pwd)"
CHROME="${CHROME:-}"
for c in "$CHROME" "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" google-chrome chromium chromium-browser; do
  [ -n "$c" ] && { [ -x "$c" ] || command -v "$c" >/dev/null; } && { CHROME="$c"; break; }
done
[ -n "$CHROME" ] || { echo "no Chrome or Chromium found; set CHROME" >&2; exit 1; }
PROFILE=$(mktemp -d "${TMPDIR:-/tmp}/shadowbook-chrome-XXXXXX")
trap 'rm -rf "$PROFILE"' EXIT
"$CHROME" --headless=new --disable-gpu --hide-scrollbars --force-device-scale-factor=1 \
  --user-data-dir="$PROFILE" --window-size=1280,640 \
  --screenshot="$R/docs/img/social-preview.png" "file://$R/tools/demo/social-preview.html" 2>/dev/null
ls -la "$R/docs/img/social-preview.png"
