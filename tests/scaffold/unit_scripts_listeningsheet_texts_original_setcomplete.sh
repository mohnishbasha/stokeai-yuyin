#!/usr/bin/env bash
# LS-07: the utterance set parses (40 rows, 10 per language) and the generator's own tests pass.
source "$(dirname "$0")/lib.sh"
cd "$ROOT"
cargo test -q -p yuyin-gateway --example listening_sheet --locked >/dev/null 2>&1 || { echo "FAIL: generator tests failed"; exit 1; }
echo "ok: unit_scripts_listeningsheet_texts_original_setcomplete"
