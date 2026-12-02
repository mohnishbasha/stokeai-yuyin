#!/usr/bin/env bash
# SC-47: scripts/fetch-models.sh verifies SHA-256 for every listed file. A matching file is
# kept and recorded in MANIFEST.sha256; a mismatching one is deleted and the script exits non-zero.
# An empty list still produces MANIFEST.sha256 and MODELS.md. Uses file:// sources, no network.
source "$(dirname "$0")/lib.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
printf 'weights' >"$work/src.bin"
good="$(printf 'weights' | shasum -a 256 | cut -d' ' -f1)"
export YUYIN_MODELS_DIR="$work/out"

: >"$work/empty.list"
YUYIN_MODELS_LIST="$work/empty.list" bash "$ROOT/scripts/fetch-models.sh" >/dev/null
[[ -f "$work/out/MANIFEST.sha256" && ! -s "$work/out/MANIFEST.sha256" && -f "$work/out/MODELS.md" ]] \
  || { echo "FAIL: empty list did not produce an empty manifest and MODELS.md"; exit 1; }

echo "$good  voice/a.bin  file://$work/src.bin" >"$work/good.list"
YUYIN_MODELS_LIST="$work/good.list" bash "$ROOT/scripts/fetch-models.sh" >/dev/null
[[ "$(cat "$work/out/voice/a.bin")" == "weights" && "$(cat "$work/out/MANIFEST.sha256")" == "$good  voice/a.bin" ]] \
  || { echo "FAIL: good entry not fetched and recorded"; exit 1; }

bad="$(printf '%064d' 0)"
echo "$bad  voice/b.bin  file://$work/src.bin" >"$work/bad.list"
if YUYIN_MODELS_LIST="$work/bad.list" bash "$ROOT/scripts/fetch-models.sh" >/dev/null 2>"$work/err"; then
  echo "FAIL: checksum mismatch exited 0"; exit 1
fi
grep -q "checksum mismatch for voice/b.bin" "$work/err" && [[ ! -e "$work/out/voice/b.bin" ]] \
  || { echo "FAIL: mismatch not reported or file kept"; exit 1; }

# A file that is not in the list must fail the run and be left in place.
rm -rf "$work/out"
YUYIN_MODELS_LIST="$work/good.list" bash "$ROOT/scripts/fetch-models.sh" >/dev/null
printf 'stray' >"$work/out/stray.bin"
if YUYIN_MODELS_LIST="$work/good.list" bash "$ROOT/scripts/fetch-models.sh" >/dev/null 2>"$work/err"; then
  echo "FAIL: unlisted file exited 0"; exit 1
fi
grep -q "stray.bin" "$work/err" && [[ -f "$work/out/stray.bin" ]] \
  || { echo "FAIL: unlisted file not reported or deleted"; exit 1; }
echo "ok: unit_scripts_fetchmodels_checksum_mismatch_fails"
