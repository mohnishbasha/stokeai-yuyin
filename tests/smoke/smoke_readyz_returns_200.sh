#!/usr/bin/env bash
# Smoke: GET /readyz on the running stack returns 200 once the node is ready. URL from YUYIN_SMOKE_URL.
set -euo pipefail
url="${YUYIN_SMOKE_URL:-http://127.0.0.1:8080}"
code="$(curl -s -o /dev/null -w '%{http_code}' --max-time 5 "$url/readyz" || true)"
[[ "$code" == "200" ]] || { echo "FAIL: $url/readyz returned ${code:-no response}"; exit 1; }
echo "ok: smoke_readyz_returns_200"
