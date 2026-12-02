#!/usr/bin/env bash
# LS-06: the score sheet has the header and one row per utterance, matching the utterance set.
source "$(dirname "$0")/lib.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
set_file="$ROOT/scripts/listening/utterances.tsv"
"$ROOT/scripts/listening-sheet.sh" --dev --out "$tmp/out" >/dev/null 2>&1 || { echo "FAIL: --dev run failed"; exit 1; }
want_header="voice,engine,utterance_id,language,category,text,audio_file,intelligibility,naturalness,defect,listener,notes"
sheets=0
for csv in "$tmp"/out/*/score-sheet.csv; do
  sheets=$((sheets + 1))
  d="$(dirname "$csv")"
  [[ "$(head -n 1 "$csv")" == "$want_header" ]] || { echo "FAIL: $csv header differs"; exit 1; }
  [[ "$(tail -n +2 "$csv" | wc -l | tr -d ' ')" == "40" ]] || { echo "FAIL: $csv does not have 40 rows"; exit 1; }
  ids="$(tail -n +2 "$csv" | cut -d, -f3 | sort)"
  [[ "$ids" == "$(tail -n +2 "$set_file" | cut -f1 | sort)" ]] || { echo "FAIL: $csv ids differ from the utterance set"; exit 1; }
  [[ "$(echo "$ids" | sort -u | wc -l | tr -d ' ')" == "40" ]] || { echo "FAIL: $csv has duplicate ids"; exit 1; }
  for lang in hi hinglish en-IN en-US; do
    for cat in money datetime otp name; do
      c="$(tail -n +2 "$csv" | awk -F, -v l="$lang" -v c="$cat" '$4 == l && $5 == c' | wc -l | tr -d ' ')"
      [[ "$c" == "2" ]] || { echo "FAIL: $csv has $c $lang/$cat rows, want 2"; exit 1; }
    done
  done
  # The score columns are left empty for the listener.
  if tail -n +2 "$csv" | grep -vq ',,,,,$'; then echo "FAIL: $csv has a row with filled score columns"; exit 1; fi
  while IFS= read -r f; do
    [[ -f "$d/$f" ]] || { echo "FAIL: $csv names missing file $f"; exit 1; }
  done < <(tail -n +2 "$csv" | cut -d, -f3 | sed 's/$/.wav/')
done
[[ "$sheets" -ge 1 ]] || { echo "FAIL: no sheet written"; exit 1; }
echo "ok: unit_scripts_listeningsheet_csv_hasutteranceperrow ($sheets sheets)"
