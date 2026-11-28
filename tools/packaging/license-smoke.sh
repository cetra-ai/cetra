#!/usr/bin/env bash
# Checks which build profile an image was built with, by the licence keys it trusts (D-N-39):
# it runs the image with the `dev-1` test licence (fixtures/license/tokens/active.token), signs
# in as the init admin and reads the licence status. A debug build trusts `dev-1` (D-P-6), so
# the status is `active`; a release build refuses it, so the status is `invalid`.
#
# Usage: license-smoke.sh <image> <trusted|refused>
#   trusted  the image must accept dev-1 (a `-debug` image)
#   refused  the image must refuse it (every other image)
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
if [[ $# -ne 2 ]]; then
  echo "usage: license-smoke.sh <image> <trusted|refused>" >&2
  exit 2
fi
image="$1"
case "$2" in
  trusted) expected=active ;;
  refused) expected=invalid ;;
  *)
    echo "license-smoke: expected trusted or refused, not $2" >&2
    exit 2
    ;;
esac
name="cetra-license-smoke-$$"
origin="http://localhost:8080"
email="smoke@example.com"
password="cetra-smoke-1"
dir="$(mktemp -d)"

cleanup() {
  docker rm -f "$name" >/dev/null 2>&1 || true
  rm -rf "$dir"
}
trap cleanup EXIT

# No heartbeat from a test container (track TL M4). A commit older than the setting refuses it as
# an unknown CETRA_* variable, so it is set only when the checked-out server knows it
# (commit-images.yml builds older commits with this script).
telemetry=()
if grep -q '"CETRA_TELEMETRY"' "$root/crates/server/src/config.rs"; then
  telemetry=(
    -e CETRA_TELEMETRY=off
  )
fi

docker run -d --name "$name" \
  "${telemetry[@]}" \
  -p 127.0.0.1::8080 \
  -e CETRA_PUBLIC_URL="$origin" \
  -e CETRA_LICENSE_KEY="$(tr -d '[:space:]' <"$root/fixtures/license/tokens/active.token")" \
  -e CETRA_INIT_ADMIN_EMAIL="$email" \
  -e CETRA_INIT_ADMIN_PASSWORD="$password" \
  -e CETRA_INIT_ORG=Smoke \
  -e CETRA_INIT_PROJECT=Smoke \
  "$image" >/dev/null
base="http://127.0.0.1:$(docker port "$name" 8080/tcp | head -n1 | sed 's/.*://')"

ready=0
for _ in $(seq 1 120); do
  if curl -sf "$base/readyz" >/dev/null; then
    ready=1
    break
  fi
  sleep 1
done
if [[ "$ready" -ne 1 ]]; then
  docker logs "$name" >&2
  echo "license-smoke: $base/readyz did not answer 200 within 120 s" >&2
  exit 1
fi

# A state-changing request must carry the public URL's origin.
status="$(curl -s -o /dev/null -w '%{http_code}' -c "$dir/cookies" -X POST "$base/api/auth/login" \
  -H "Origin: $origin" \
  -H 'Content-Type: application/json' \
  --data "{\"email\":\"$email\",\"password\":\"$password\"}" || true)"
if [[ "$status" != "200" ]]; then
  docker logs "$name" >&2
  echo "license-smoke: POST /api/auth/login answered $status" >&2
  exit 1
fi

actual="$(curl -sf -b "$dir/cookies" "$base/api/v1/admin/license" |
  python3 -c 'import json, sys; print(json.load(sys.stdin)["status"])')"
if [[ "$actual" != "$expected" ]]; then
  echo "license-smoke: $image reports the dev-1 licence as '$actual', expected '$expected' ($2)" >&2
  exit 1
fi
echo "license-smoke: $image $2 dev-1 (licence status $actual)"
