#!/usr/bin/env bash
# SC-45: the models layer digest of the `full` image does not change when only Rust code changes.
# Copies the tree to a scratch directory, builds the image, changes a literal in a Rust source
# file, rebuilds, and compares layers. The binary layer must differ (the change took effect) and
# the models layer must be identical. The second build forces the models stage to rebuild with
# --no-cache-filter, so equality comes from byte-reproducible content, not from a cache hit.
# Needs Docker with BuildKit. Takes one full Rust build plus an incremental one.
source "$(dirname "$0")/lib.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"; docker rmi -f yuyin-gateway:sc45-a yuyin-gateway:sc45-b >/dev/null 2>&1 || true' EXIT
tar -C "$ROOT" --exclude=.git --exclude=target --exclude=node_modules --exclude=.claude \
  --exclude=models -cf - . | tar -C "$work" -xf -
cd "$work"
bash scripts/fetch-models.sh >/dev/null
build() {
  docker build --quiet -f deploy/docker/Dockerfile.gateway --target full --build-context modelsctx=models \
    "${@:2}" -t "$1" . >/dev/null
}
layers() { docker inspect -f '{{range .RootFS.Layers}}{{println .}}{{end}}' "$1" | sed '/^$/d'; }

build yuyin-gateway:sc45-a
# A literal change, so the compiled binary differs (a comment would not change it).
sed -i.bak "s/from_secs(3)/from_secs(4)/" crates/yuyin-gateway/src/main.rs
grep -q "from_secs(4)" crates/yuyin-gateway/src/main.rs
# A fresh checkout fetches again at a later time, so mtimes differ before the script fixes them.
touch -t 202001010000 models models/*
bash scripts/fetch-models.sh >/dev/null
build yuyin-gateway:sc45-b --no-cache-filter models

a_models="$(layers yuyin-gateway:sc45-a | tail -1)"
b_models="$(layers yuyin-gateway:sc45-b | tail -1)"
a_bin="$(layers yuyin-gateway:sc45-a | sed -n '$!p' | tail -2 | head -1)"
b_bin="$(layers yuyin-gateway:sc45-b | sed -n '$!p' | tail -2 | head -1)"
[[ -n "$a_models" && "$a_models" == "$b_models" ]] \
  || { echo "FAIL: models layer changed ($a_models -> $b_models)"; layers yuyin-gateway:sc45-a | tail -4; echo; layers yuyin-gateway:sc45-b | tail -4; exit 1; }
[[ "$a_bin" != "$b_bin" ]] || { echo "FAIL: binary layer did not change, the Rust change had no effect"; exit 1; }
echo "ok: integration_image_modelslayer_rustonlychange_digestunchanged ($a_models)"
