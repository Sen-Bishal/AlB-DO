#!/usr/bin/env bash
# Deploy a fresh ALBEDO app the two ways a customer does, and use it over HTTP.
#
#   scripts/ci/deploy-smoke.sh <linux albedo binary>
#
# 1. `albedo ship --target binary`: run the one file, sign the guestbook, stop
#    it, start it again on the same database, the row is still there.
# 2. `albedo ship --target docker`, twice: on a staged binary and on the
#    runtime image (built here the way the release builds it). Each time
#    `docker build`, `docker run` with a named volume, sign the guestbook,
#    `docker restart`, the row is still there.
#
# Why it exists: no CI job ever served a request from a shipped app. The
# docker path once could not build an image in any version and nobody knew
# (6 Sep). P-deployable D2, T-0155.
#
# Needs: Linux, bash, python3, curl-free (the probe is stdlib Python), docker
# for step 2. Set SKIP_DOCKER=1 to run step 1 only.
set -euo pipefail

ALBEDO="$(realpath "${1:?usage: deploy-smoke.sh <linux albedo binary>}")"
HERE="$(cd "$(dirname "$0")" && pwd)"
PROBE=(python3 "$HERE/deploy_probe.py")
WORK="$(mktemp -d)"
export ALBEDO_NO_TUI=1 NO_COLOR=1
IMAGE="albedo-deploy-smoke:$$"
VOLUME="albedo-deploy-smoke-$$"
CONTAINER="albedo-deploy-smoke-$$"
RUNTIME_IMAGE="albedo-runtime-smoke:$$"
APP_PID=""

cleanup() {
  [ -n "$APP_PID" ] && kill "$APP_PID" 2>/dev/null || true
  if [ "${SKIP_DOCKER:-0}" != 1 ] && command -v docker >/dev/null; then
    docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    docker volume rm -f "$VOLUME" >/dev/null 2>&1 || true
    docker image rm -f "$IMAGE" "$RUNTIME_IMAGE" >/dev/null 2>&1 || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT

step() { printf '\n== %s\n' "$*"; }

step "albedo $("$ALBEDO" --version): init and build a fresh app"
cd "$WORK"
"$ALBEDO" init app >/dev/null
cd app
"$ALBEDO" build >/dev/null

step "ship --target binary, serve, write, restart, read"
"$ALBEDO" ship --target binary
BIN="$(ls "$WORK"/app/*.albedo-bin)"
PORT=37311
BASE="http://127.0.0.1:$PORT"
run_binary() {
  ALBEDO_FORGE_DB="$WORK/binary.db" "$BIN" --host 127.0.0.1 --port "$PORT" \
    >"$WORK/binary.log" 2>&1 &
  APP_PID=$!
  "${PROBE[@]}" wait "$BASE" || { cat "$WORK/binary.log"; exit 1; }
}
run_binary
"${PROBE[@]}" write "$BASE" "binary-row-$$"
kill "$APP_PID"; wait "$APP_PID" 2>/dev/null || true; APP_PID=""
run_binary
"${PROBE[@]}" read "$BASE" "binary-row-$$"
kill "$APP_PID"; wait "$APP_PID" 2>/dev/null || true; APP_PID=""

if [ "${SKIP_DOCKER:-0}" = 1 ]; then
  step "SKIP_DOCKER=1: docker step skipped"
  exit 0
fi

# Build the app's image, run it on a fresh volume, write, restart, read.
docker_case() {
  label=$1 port=$2
  docker build -q -t "$IMAGE" "$WORK/app" >/dev/null
  # The host the browser would use: the action door checks Origin against
  # ALBEDO_PUBLIC_ORIGIN.
  BASE="http://localhost:$port"
  docker volume rm -f "$VOLUME" >/dev/null 2>&1 || true
  docker volume create "$VOLUME" >/dev/null
  docker run -d --name "$CONTAINER" -p "127.0.0.1:$port:3000" \
    -v "$VOLUME:/data" -e "ALBEDO_PUBLIC_ORIGIN=http://localhost:$port" \
    "$IMAGE" >/dev/null
  "${PROBE[@]}" wait "$BASE" || { docker logs "$CONTAINER"; exit 1; }
  "${PROBE[@]}" write "$BASE" "$label-row-$$"
  docker restart "$CONTAINER" >/dev/null
  "${PROBE[@]}" wait "$BASE" || { docker logs "$CONTAINER"; exit 1; }
  "${PROBE[@]}" read "$BASE" "$label-row-$$"
  docker rm -f "$CONTAINER" >/dev/null
}
rm -f "$WORK"/app/*.albedo-bin

# 2a. A staged binary: how an unreleased albedo gets into the image.
step "ship --target docker with a staged albedo-linux-amd64: build, run, write, restart, read"
cp "$ALBEDO" "$WORK/app/albedo-linux-amd64"
"$ALBEDO" ship --target docker
grep -q '^COPY albedo-linux-amd64 ' "$WORK/app/Dockerfile"
docker_case staged 37312
rm -f "$WORK/app/albedo-linux-amd64"

# 2b. The runtime image: what a customer's Dockerfile builds on. The released
# one does not exist for an unreleased albedo, so build the same image the
# release builds (install/docker/Dockerfile.runtime) around this binary and
# name it with ALBEDO_RUNTIME_IMAGE.
step "ship --target docker on the runtime image: build, run, write, restart, read"
RUNTIME_CTX="$WORK/runtime-image"
mkdir -p "$RUNTIME_CTX/bin/amd64"
cp "$ALBEDO" "$RUNTIME_CTX/bin/amd64/albedo"
cp "$HERE/../../install/docker/Dockerfile.runtime" "$RUNTIME_CTX/Dockerfile"
docker build -q -t "$RUNTIME_IMAGE" "$RUNTIME_CTX" >/dev/null
ALBEDO_RUNTIME_IMAGE="$RUNTIME_IMAGE" "$ALBEDO" ship --target docker
grep -q "^FROM $RUNTIME_IMAGE AS builder" "$WORK/app/Dockerfile"
grep -q "^FROM $RUNTIME_IMAGE AS runtime" "$WORK/app/Dockerfile"
docker_case image 37313

# Without the override, the Dockerfile names this albedo's released image.
"$ALBEDO" ship --target docker >/dev/null
VERSION="$("$ALBEDO" --version | sed 's/^albedo //')"
grep -q "^FROM ghcr.io/sen-bishal/albedo:$VERSION AS builder" "$WORK/app/Dockerfile"

step "deploy smoke: binary, staged docker and runtime-image docker all serve, write and survive a restart"
