#!/usr/bin/env bash
# Fetches the model files listed in config/models.sha256 into ./models and verifies each
# SHA-256 (ADR-015, MODELS.md). A mismatch deletes the file and exits non-zero.
#
# Always leaves models/MANIFEST.sha256 (checksums only, `sha256sum -c` format) and
# models/MODELS.md in place, even when the list is empty, so the image `models` stage always
# has input. Mtimes are fixed so the resulting image layer is byte-reproducible.
#
# Env: YUYIN_MODELS_LIST (list file, default config/models.sha256),
#      YUYIN_MODELS_DIR (output directory, default ./models).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LIST="${YUYIN_MODELS_LIST:-$ROOT/config/models.sha256}"
OUT="${YUYIN_MODELS_DIR:-$ROOT/models}"
mkdir -p "$OUT"

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}

manifest="$OUT/MANIFEST.sha256"
: >"$manifest"
count=0
while IFS= read -r line || [[ -n "$line" ]]; do
  [[ -z "${line//[[:space:]]/}" || "$line" =~ ^[[:space:]]*# ]] && continue
  read -r want rel url <<<"$line"
  [[ "$want" =~ ^[0-9a-f]{64}$ && -n "$rel" && -n "$url" ]] \
    || { echo "fetch-models: malformed entry: $line" >&2; exit 1; }
  [[ "$rel" != /* && "$rel" != *..* ]] \
    || { echo "fetch-models: unsafe path: $rel" >&2; exit 1; }
  dest="$OUT/$rel"
  mkdir -p "$(dirname "$dest")"
  if [[ ! -f "$dest" || "$(sha256_of "$dest")" != "$want" ]]; then
    echo "fetch-models: downloading $rel"
    curl -fsSL --retry 3 -o "$dest" "$url"
  fi
  got="$(sha256_of "$dest")"
  if [[ "$got" != "$want" ]]; then
    rm -f "$dest"
    echo "fetch-models: checksum mismatch for $rel (want $want, got $got)" >&2
    exit 1
  fi
  echo "$want  $rel" >>"$manifest"
  count=$((count + 1))
done <"$LIST"

cp "$ROOT/MODELS.md" "$OUT/MODELS.md"
# Anything else in $OUT would enter the image with no checksum or licence check. Fail, never delete.
stray=""
while IFS= read -r f; do
  rel="${f#"$OUT"/}"
  [[ "$rel" == MANIFEST.sha256 || "$rel" == MODELS.md ]] && continue
  awk -v r="$rel" '{ sub(/^[0-9a-f]+  /, ""); if ($0 == r) found = 1 } END { exit !found }' "$manifest" \
    || stray+="  $rel"$'\n'
done < <(find "$OUT" -type f | sort)
if [[ -n "$stray" ]]; then
  printf 'fetch-models: files in %s are not listed in %s (remove them or list them with a checksum):\n%s' "$OUT" "$LIST" "$stray" >&2
  exit 1
fi
# Fixed mtimes keep the layer digest independent of when the files were fetched.
find "$OUT" -exec touch -t 197001010000 {} +
echo "fetch-models: $count model file(s) verified in $OUT"
