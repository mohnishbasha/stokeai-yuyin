#!/usr/bin/env bash
# SC-43: `make image && make up && make smoke` passes with ENGINE=fake, `make up` waits on the
# image's own health check (the `healthcheck` subcommand), and the stack is removed.
# Needs Docker. Uses a non-default host port and project name so a running stack is untouched.
source "$(dirname "$0")/lib.sh"
cd "$ROOT"
export ENGINE=fake YUYIN_PORT=28082 YUYIN_SMOKE_URL=http://127.0.0.1:28082 COMPOSE_PROJECT_NAME=yuyin-sc43
trap 'docker compose -f deploy/compose/docker-compose.local.yml down --remove-orphans >/dev/null 2>&1 || true' EXIT
make --no-print-directory image >/dev/null
make --no-print-directory up
health="$(docker inspect -f '{{.State.Health.Status}}' "${COMPOSE_PROJECT_NAME}-gateway-1")"
[[ "$health" == "healthy" ]] || { echo "FAIL: gateway container health is $health"; exit 1; }
make --no-print-directory smoke
echo "ok: e2e_image_full_makeupsmoke_fakeengine_passes"
