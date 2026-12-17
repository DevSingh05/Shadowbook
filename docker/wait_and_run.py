"""Waits until Shadowbook answers on $SHADOWBOOK_URL, then runs the given command.

The runtime image has no shell or curl for a compose healthcheck, so the bot waits instead:
it posts a `meta` request to /info, which answers once the server is up and has market data.
"""

import json
import os
import subprocess
import sys
import time
import urllib.request

url = os.environ.get("SHADOWBOOK_URL", "http://shadowbook:3001")
deadline = time.time() + float(os.environ.get("SHADOWBOOK_WAIT_SECS", "60"))
while True:
    try:
        request = urllib.request.Request(
            f"{url}/info",
            data=json.dumps({"type": "meta"}).encode(),
            headers={"Content-Type": "application/json"},
        )
        with urllib.request.urlopen(request, timeout=2) as response:
            if response.status == 200 and json.load(response).get("universe"):
                break
    except Exception as exc:  # noqa: BLE001 - not up yet, whatever the reason
        reason = exc
    else:
        reason = "no universe in meta yet"
    if time.time() > deadline:
        sys.exit(f"Shadowbook at {url} did not answer: {reason}")
    time.sleep(0.5)

print(f"Shadowbook is up at {url}", flush=True)
sys.exit(subprocess.call(sys.argv[1:]))
