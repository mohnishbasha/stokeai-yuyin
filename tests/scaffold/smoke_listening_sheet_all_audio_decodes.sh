#!/usr/bin/env bash
# LS-02: every rendered file is a valid mono 24 kHz 16-bit PCM WAV whose sizes match the file and
# that is not silent.
source "$(dirname "$0")/lib.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
"$ROOT/scripts/listening-sheet.sh" --dev --out "$tmp/out" >/dev/null 2>&1 || { echo "FAIL: --dev run failed"; exit 1; }
le32() { od -An -tu4 -j"$2" -N4 "$1" | tr -d ' '; }
le16() { od -An -tu2 -j"$2" -N2 "$1" | tr -d ' '; }
count=0
while IFS= read -r f; do
  count=$((count + 1))
  size="$(wc -c < "$f" | tr -d ' ')"
  [[ "$(head -c 4 "$f")" == "RIFF" && "$(dd if="$f" bs=1 skip=8 count=4 2>/dev/null)" == "WAVE" ]] || { echo "FAIL: $f is not RIFF/WAVE"; exit 1; }
  [[ "$(le16 "$f" 20)" == "1" && "$(le16 "$f" 22)" == "1" && "$(le32 "$f" 24)" == "24000" && "$(le16 "$f" 34)" == "16" ]] || { echo "FAIL: $f has the wrong format fields"; exit 1; }
  [[ "$(le32 "$f" 4)" == "$((size - 8))" ]] || { echo "FAIL: $f RIFF size does not match the file"; exit 1; }
  [[ "$(le32 "$f" 40)" == "$((size - 44))" && "$size" -gt 44 ]] || { echo "FAIL: $f data size does not match the file"; exit 1; }
  tail -c +45 "$f" | od -An -v -tx1 | tr -d ' \n0' | grep -q . || { echo "FAIL: $f is silent"; exit 1; }
done < <(find "$tmp/out" -name '*.wav')
[[ "$count" -ge 40 ]] || { echo "FAIL: only $count files"; exit 1; }
echo "ok: smoke_listening_sheet_all_audio_decodes ($count files)"
