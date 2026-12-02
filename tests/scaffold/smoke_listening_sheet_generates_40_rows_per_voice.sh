#!/usr/bin/env bash
# LS-01: a --dev run renders 40 audio files and a CSV with 10 rows per language for every dev voice.
source "$(dirname "$0")/lib.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
"$ROOT/scripts/listening-sheet.sh" --dev --out "$tmp/out" >/dev/null 2>&1 || { echo "FAIL: --dev run failed"; exit 1; }
voices=0
for d in "$tmp"/out/*/; do
  v="$(basename "$d")"
  voices=$((voices + 1))
  n="$(find "$d" -name '*.wav' | wc -l | tr -d ' ')"
  [[ "$n" == "40" ]] || { echo "FAIL: $v has $n audio files, want 40"; exit 1; }
  [[ -f "$d/score-sheet.csv" ]] || { echo "FAIL: $v has no score-sheet.csv"; exit 1; }
  for lang in hi hinglish en-IN en-US; do
    c="$(tail -n +2 "$d/score-sheet.csv" | awk -F, -v l="$lang" '$4 == l' | wc -l | tr -d ' ')"
    [[ "$c" == "10" ]] || { echo "FAIL: $v has $c $lang rows, want 10"; exit 1; }
  done
done
[[ "$voices" -ge 1 ]] || { echo "FAIL: no voice directory written"; exit 1; }
echo "ok: smoke_listening_sheet_generates_40_rows_per_voice ($voices voices)"
