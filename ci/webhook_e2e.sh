#!/usr/bin/env bash
# Local e2e: the `serve` image (Dockerfile --target serve) against a real
# Postgres, in one rootless podman pod. Runs on an amd64 build host (MS-A2);
# it builds and runs images locally and never pushes or deploys anything.
#
#   1  the image runs as uid 10001 on a read-only rootfs; /readyz answers 200
#   2  a signed request writes a row and answers with it; Postgres has it
#   3  a second signed request updates it (upsert); read back from Postgres
#   4  unsigned, wrong signature, stale timestamp: 401; signed bad body: 422
#   5  neither the route secret nor the database password reaches the logs
#   6  SIGTERM: the service drains and exits 0
#
# Usage: ci/webhook_e2e.sh
#   IMAGE=localhost/noetl-serve-e2e:local  image tag (built unless BUILD=0)
#   BUILD=0                                 reuse an already built IMAGE
#   PORT=18080                              host port for the pod (127.0.0.1)
#   PG_IMAGE=docker.io/library/postgres:16-alpine
set -euo pipefail
cd "$(dirname "$0")/.."
command -v podman >/dev/null || { echo "REFUSED: podman not found"; exit 2; }
command -v openssl >/dev/null || { echo "REFUSED: openssl not found"; exit 2; }
IMAGE=${IMAGE:-localhost/noetl-serve-e2e:local}
PG_IMAGE=${PG_IMAGE:-docker.io/library/postgres:16-alpine}
PORT=${PORT:-18080}
POD=noetl-wh-e2e-$$
B=http://127.0.0.1:$PORT
HOOK_SECRET=$(openssl rand -hex 32)
DB_PASSWORD=$(openssl rand -hex 16)
pass=0; fails=()
ok()   { pass=$((pass+1)); printf '  ok   %s\n' "$*"; }
bad()  { fails+=("$*"); printf '  FAIL %s\n' "$*"; }
step() { printf '\n== %s\n' "$*"; }
cleanup() {
  local rc=$?
  podman pod rm -f "$POD" >/dev/null 2>&1 || true
  echo; echo "passed: $pass  failed: ${#fails[@]}"
  for f in ${fails[@]+"${fails[@]}"}; do echo "  - $f"; done
  # An EXIT trap's own status is ignored: exit explicitly.
  if [ "$rc" -ne 0 ] || [ ${#fails[@]} -ne 0 ]; then exit 1; fi
  exit 0
}
trap cleanup EXIT

if [ "${BUILD:-1}" != 0 ]; then
  step "build $IMAGE (--target serve, playbooks: examples/webhook)"
  podman build --target serve --build-arg PLAYBOOKS=examples/webhook -t "$IMAGE" .
fi

step "pod: postgres + the serve image"
podman pod create --name "$POD" -p "127.0.0.1:$PORT:8080" >/dev/null
# The data directory on tmpfs: no anonymous volume is left behind.
podman run -d --pod "$POD" --name "$POD-pg" --tmpfs /var/lib/postgresql/data \
  -e POSTGRES_USER=app -e POSTGRES_PASSWORD="$DB_PASSWORD" -e POSTGRES_DB=orders \
  "$PG_IMAGE" >/dev/null
for _ in $(seq 1 60); do
  podman exec "$POD-pg" pg_isready -U app -d orders -h 127.0.0.1 >/dev/null 2>&1 && break
  sleep 1
done
psql() { podman exec "$POD-pg" psql -U app -d orders -h 127.0.0.1 -tAc "$1"; }
psql "CREATE TABLE order_state (order_id text PRIMARY KEY, status text NOT NULL, updated_at timestamptz NOT NULL DEFAULT now())" >/dev/null
# Every route credential must resolve under --strict; only orders/record is
# exercised here, the others get throwaway values.
podman run -d --pod "$POD" --name "$POD-svc" --read-only \
  -e NOETL_CREDENTIAL_ORDER_EVENTS_DB_HOOK="$HOOK_SECRET" \
  -e NOETL_CREDENTIAL_ORDERS_DB="{\"host\":\"127.0.0.1\",\"port\":5432,\"user\":\"app\",\"password\":\"$DB_PASSWORD\",\"database\":\"orders\"}" \
  -e NOETL_CREDENTIAL_ORDER_STATUS_HOOK="$(openssl rand -hex 24)" \
  -e NOETL_CREDENTIAL_ORDER_EVENTS_HOOK="$(openssl rand -hex 24)" \
  -e NOETL_CREDENTIAL_RECORD_LOOKUP_HOOK="$(openssl rand -hex 24)" \
  "$IMAGE" >/dev/null

step "1 startup"
ready=
for _ in $(seq 1 60); do
  [ "$(curl -s -o /dev/null -w '%{http_code}' "$B/readyz" || true)" = 200 ] && { ready=1; break; }
  sleep 0.5
done
[ -n "$ready" ] && ok "/readyz 200" || { bad "/readyz never answered 200"; podman logs "$POD-svc" | tail -20; exit 1; }
uid=$(podman exec "$POD-svc" id -u)
[ "$uid" = 10001 ] && ok "runs as uid 10001" || bad "runs as uid $uid"
[ "$(podman inspect --format '{{.HostConfig.ReadonlyRootfs}}' "$POD-svc")" = true ] && ok "rootfs is read-only" || bad "rootfs is writable"

sign() { # $1 timestamp, $2 body
  printf '%s.%s' "$1" "$2" | openssl dgst -sha256 -hmac "$HOOK_SECRET" -r | cut -d' ' -f1
}
post() { # $1 body, then extra curl args; prints "<status> <body>"
  local body=$1; shift
  curl -s -w ' %{http_code}' "$B/hooks/orders/record" -H 'content-type: application/json' "$@" -d "$body"
}
signed() { # $1 body
  local ts; ts=$(date +%s)
  post "$1" -H "x-signature: sha256=$(sign "$ts" "$1")" -H "x-timestamp: $ts"
}
status_of() { echo "${1##* }"; }

step "2 a signed request writes a row"
out=$(signed '{"order_id": "AB-1042", "status": "paid"}')
[ "$(status_of "$out")" = 200 ] && ok "200" || bad "signed request: $out"
echo "$out" | grep -q 'AB-1042' && echo "$out" | grep -q 'paid' && ok "answers with the stored row" || bad "answer: $out"
[ "$(psql "SELECT status FROM order_state WHERE order_id = 'AB-1042'")" = paid ] && ok "row in Postgres" || bad "row not written"

step "3 an update, read back"
out=$(signed '{"order_id": "AB-1042", "status": "shipped"}')
[ "$(status_of "$out")" = 200 ] && ok "200" || bad "update: $out"
echo "$out" | grep -q 'shipped' && ok "answers with the updated row" || bad "update answer: $out"
[ "$(psql "SELECT status FROM order_state WHERE order_id = 'AB-1042'")" = shipped ] && ok "Postgres has the update" || bad "update not written"
[ "$(psql "SELECT count(*) FROM order_state")" = 1 ] && ok "one row (upsert)" || bad "duplicate rows"

step "4 refusals"
body='{"order_id": "AB-7", "status": "paid"}'
ts=$(date +%s); old=$((ts - 3600))
[ "$(status_of "$(post "$body")")" = 401 ] && ok "unsigned 401" || bad "unsigned not refused"
[ "$(status_of "$(post "$body" -H "x-signature: sha256=$(sign "$ts" '{}')" -H "x-timestamp: $ts")")" = 401 ] && ok "wrong signature 401" || bad "wrong signature not refused"
[ "$(status_of "$(post "$body" -H "x-signature: sha256=$(sign "$old" "$body")" -H "x-timestamp: $old")")" = 401 ] && ok "stale timestamp 401" || bad "stale timestamp not refused"
[ "$(status_of "$(signed '{"order_id": "AB-7", "status": "lost"}')")" = 422 ] && ok "schema violation 422" || bad "schema violation not 422"
[ "$(psql "SELECT count(*) FROM order_state WHERE order_id = 'AB-7'")" = 0 ] && ok "nothing written by refused requests" || bad "a refused request wrote"

step "5 logs"
logs=$(podman logs "$POD-svc" 2>&1)
echo "$logs" | grep -qF "$HOOK_SECRET" && bad "route secret in the logs" || ok "route secret not in the logs"
echo "$logs" | grep -qF "$DB_PASSWORD" && bad "database password in the logs" || ok "database password not in the logs"
echo "$logs" | grep -qF 'AB-1042' && bad "request values in the logs" || ok "request values not in the logs"

step "6 SIGTERM"
podman stop -t 15 "$POD-svc" >/dev/null
code=$(podman inspect --format '{{.State.ExitCode}}' "$POD-svc")
[ "$code" = 0 ] && ok "exits 0 after draining" || bad "exit code $code"
