#!/usr/bin/env bash
# Local e2e: Pub/Sub push deliveries to `noetl serve --webhooks` with
# `auth.kind: google_oidc`, against the real binary. Google is not contacted:
# the tokens are signed with a key generated here, and the JWKS is served on
# loopback (--google-jwks-url). Nothing is built in the cloud, pushed or
# deployed.
#
#   1  startup: /readyz 200, the JWKS fetched
#   2  an envelope with a valid token: 204, the run got typed, defanged fields
#   3  its redelivery: 200 (acked) without a second run
#   4  a failing run: 500, and its redelivery runs again
#   5  malformed envelope 400, data against the schema 422, nothing runs
#   6  no token, another audience, another account, expired, another key: 401
#   7  an unwrapped push (--push-no-wrapper-write-metadata): 204
#   8  no token reaches the logs (debug level)
#   9  SIGTERM: the server exits 0
#
# Usage: ci/pubsub_push_e2e.sh [path/to/noetl]   (default target/debug/noetl)
#   PORT=18090 JWKS_PORT=18091
set -euo pipefail
cd "$(dirname "$0")/.."
NOETL=${1:-target/debug/noetl}
[ -x "$NOETL" ] || { echo "REFUSED: $NOETL not built (cargo build)"; exit 2; }
for t in openssl python3 curl; do command -v $t >/dev/null || { echo "REFUSED: $t not found"; exit 2; }; done
PORT=${PORT:-18090}
JWKS_PORT=${JWKS_PORT:-18091}
B=http://127.0.0.1:$PORT
SA=push-sa@proj.iam.gserviceaccount.com
W=$(mktemp -d)
pass=0; fails=()
ok()   { pass=$((pass+1)); printf '  ok   %s\n' "$*"; }
bad()  { fails+=("$*"); printf '  FAIL %s\n' "$*"; }
step() { printf '\n== %s\n' "$*"; }
SERVE_PID=; JWKS_PID=
cleanup() {
  local rc=$?
  [ -n "$SERVE_PID" ] && kill "$SERVE_PID" 2>/dev/null || true
  [ -n "$JWKS_PID" ] && kill "$JWKS_PID" 2>/dev/null || true
  rm -rf "$W"
  echo; echo "passed: $pass  failed: ${#fails[@]}"
  for f in ${fails[@]+"${fails[@]}"}; do echo "  - $f"; done
  if [ "$rc" -ne 0 ] || [ ${#fails[@]} -ne 0 ]; then exit 1; fi
  exit 0
}
trap cleanup EXIT

step "keys, JWKS and playbooks"
openssl genrsa -out "$W/key.pem" 2048 2>/dev/null
openssl genrsa -out "$W/other.pem" 2048 2>/dev/null
mkdir -p "$W/jwks" "$W/playbooks"
python3 - "$W/key.pem" > "$W/jwks/certs" <<'PY'
import base64, json, subprocess, sys
hexmod = subprocess.check_output(["openssl", "rsa", "-in", sys.argv[1], "-noout", "-modulus"]).decode().strip().split("=", 1)[1]
b64 = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()
print(json.dumps({"keys": [{"kty": "RSA", "alg": "RS256", "use": "sig", "kid": "e2e-key",
                            "n": b64(bytes.fromhex(hexmod)), "e": "AQAB"}]}))
PY
(cd "$W/jwks" && exec python3 -m http.server "$JWKS_PORT" --bind 127.0.0.1 >/dev/null 2>&1) &
JWKS_PID=$!
for _ in $(seq 1 50); do
  curl -fsS "http://127.0.0.1:$JWKS_PORT/certs" >/dev/null 2>&1 && break
  sleep 0.1
done
# Fixtures only: they splice message values into a shell command, which
# defanging does not make safe (a `'` breaks out). Real playbooks bind values
# as parameters (see examples/pubsub/order_events_pubsub.yaml).
cat > "$W/playbooks/orders.yaml" <<YAML
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: orders
  expose:
    webhook:
      path: push/orders
      format: pubsub_push
      auth: { kind: google_oidc, service_accounts: [ "$SA" ] }
      input_schema:
        type: object
        properties:
          order_id: { type: string }
          note: { type: string }
          fail: { type: boolean }
        required: [ order_id, note, fail ]
workflow:
  - step: start
    tool:
      kind: shell
      cmds:
        - "echo '{{ workload.message.data.order_id }}|{{ workload.message.data.note }}|{{ workload.message.attributes.kind }}|{{ workload.message.message_id }}|{{ workload.subscription }}' >> $W/orders.out; if [ '{{ workload.message.data.fail }}' = 'True' ] || [ '{{ workload.message.data.fail }}' = 'true' ]; then exit 3; fi; echo '{\"ok\": true}'"
YAML
cat > "$W/playbooks/raw.yaml" <<YAML
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: raw
  expose:
    webhook:
      path: push/raw
      format: pubsub_push
      pubsub: { wrapper: none, attribute_headers: [ kind ] }
      auth: { kind: google_oidc, service_accounts: [ "$SA" ], audience: raw-audience }
      input_schema: { type: string }
workflow:
  - step: start
    tool:
      kind: shell
      cmds:
        - "echo '{{ workload.message.data }}|{{ workload.message.attributes.kind }}|{{ workload.message.message_id }}' >> $W/raw.out; echo '{\"ok\": true}'"
YAML

# token <key.pem> <aud> [email] [exp offset]
token() {
  python3 - "$@" <<'PY'
import base64, json, subprocess, sys, time
key, aud = sys.argv[1], sys.argv[2]
email = sys.argv[3] if len(sys.argv) > 3 else "push-sa@proj.iam.gserviceaccount.com"
exp = int(sys.argv[4]) if len(sys.argv) > 4 else 3600
b64 = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=").decode()
now = int(time.time())
head = b64(json.dumps({"alg": "RS256", "kid": "e2e-key", "typ": "JWT"}).encode())
body = b64(json.dumps({"iss": "https://accounts.google.com", "aud": aud, "iat": now, "exp": now + exp,
                       "email": email, "email_verified": True, "sub": "1"}).encode())
sig = subprocess.run(["openssl", "dgst", "-sha256", "-sign", key], input=f"{head}.{body}".encode(),
                     capture_output=True, check=True).stdout
print(f"{head}.{body}.{b64(sig)}")
PY
}
# envelope <id> <data json> [attempt]
envelope() {
  python3 - "$@" <<'PY'
import base64, json, sys
e = {"message": {"data": base64.b64encode(sys.argv[2].encode()).decode(), "attributes": {"kind": "order"},
                 "messageId": sys.argv[1], "publishTime": "2026-12-10T09:13:55.749Z"},
     "subscription": "projects/p/subscriptions/orders-push"}
if len(sys.argv) > 3:
    e["deliveryAttempt"] = int(sys.argv[3])
print(json.dumps(e))
PY
}
post() { # $1 route, $2 token ("" for none), $3 body, then extra curl args; prints the status
  local route=$1 tok=$2 body=$3; shift 3
  local auth=(); [ -n "$tok" ] && auth=(-H "authorization: Bearer $tok")
  curl -s -o /dev/null -w '%{http_code}' "$B/hooks/$route" ${auth[@]+"${auth[@]}"} "$@" --data-binary "$body"
}
runs() { [ -f "$W/$1.out" ] && wc -l < "$W/$1.out" | tr -d ' ' || echo 0; }

step "1 startup"
RUST_LOG=noetl=debug "$NOETL" serve --webhooks --no-mcp --no-agents --strict \
  --listen "127.0.0.1:$PORT" --public-url "$B" \
  --google-jwks-url "http://127.0.0.1:$JWKS_PORT/certs" \
  --playbooks "$W/playbooks" > "$W/serve.log" 2>&1 &
SERVE_PID=$!
ready=
for _ in $(seq 1 60); do
  [ "$(curl -s -o /dev/null -w '%{http_code}' "$B/readyz" || true)" = 200 ] && { ready=1; break; }
  sleep 0.5
done
[ -n "$ready" ] && ok "/readyz 200" || { bad "/readyz never answered 200"; tail -20 "$W/serve.log"; exit 1; }
grep -q "1 signing key(s)" "$W/serve.log" && ok "JWKS fetched at startup" || bad "no JWKS line: $(grep -i google "$W/serve.log" || true)"

AUD="$B/hooks/push/orders"
TOK=$(token "$W/key.pem" "$AUD")
J=(-H 'content-type: application/json')

step "2 a delivery"
s=$(post push/orders "$TOK" "$(envelope m-1 '{"order_id": "AB-1", "note": "{{ workload.secret }}", "fail": false}')" "${J[@]}")
[ "$s" = 204 ] && ok "204 (ack)" || bad "delivery: $s"
line=$(head -1 "$W/orders.out" 2>/dev/null || true)
[ "$line" = "AB-1|{ { workload.secret }}|order|m-1|projects/p/subscriptions/orders-push" ] && ok "typed, defanged fields" || bad "run saw: $line"

step "3 a redelivery"
s=$(post push/orders "$TOK" "$(envelope m-1 '{"order_id": "AB-1", "note": "{{ workload.secret }}", "fail": false}' 2)" "${J[@]}")
[ "$s" = 200 ] && ok "200 (acked, replayed)" || bad "redelivery: $s"
[ "$(runs orders)" = 1 ] && ok "no second run" || bad "runs: $(runs orders)"

step "4 a failing run"
body=$(envelope m-2 '{"order_id": "AB-2", "note": "", "fail": true}')
[ "$(post push/orders "$TOK" "$body" "${J[@]}")" = 500 ] && ok "500 (nack)" || bad "failing run not 500"
[ "$(post push/orders "$TOK" "$body" "${J[@]}")" = 500 ] && ok "its redelivery runs again" || bad "redelivery of a failure"
[ "$(runs orders)" = 3 ] && ok "ran twice" || bad "runs: $(runs orders)"

step "5 malformed and invalid"
[ "$(post push/orders "$TOK" '{"message": {}}' "${J[@]}")" = 400 ] && ok "malformed envelope 400" || bad "malformed not 400"
[ "$(post push/orders "$TOK" "$(envelope m-3 '{"note": "no id", "fail": false}')" "${J[@]}")" = 422 ] && ok "schema 422" || bad "schema not 422"
[ "$(runs orders)" = 3 ] && ok "nothing ran" || bad "runs: $(runs orders)"

step "6 tokens"
body=$(envelope m-4 '{"order_id": "AB-4", "note": "", "fail": false}')
[ "$(post push/orders "" "$body" "${J[@]}")" = 401 ] && ok "no token 401" || bad "no token"
[ "$(post push/orders "$(token "$W/key.pem" "$B/hooks/push/raw")" "$body" "${J[@]}")" = 401 ] && ok "another audience 401" || bad "audience"
[ "$(post push/orders "$(token "$W/key.pem" "$AUD" other@proj.iam.gserviceaccount.com)" "$body" "${J[@]}")" = 401 ] && ok "another account 401" || bad "account"
[ "$(post push/orders "$(token "$W/key.pem" "$AUD" "$SA" -600)" "$body" "${J[@]}")" = 401 ] && ok "expired 401" || bad "expired"
[ "$(post push/orders "$(token "$W/other.pem" "$AUD")" "$body" "${J[@]}")" = 401 ] && ok "another key 401" || bad "another key"
[ "$(runs orders)" = 3 ] && ok "nothing ran" || bad "runs: $(runs orders)"

step "7 an unwrapped push"
s=$(post push/raw "$(token "$W/key.pem" raw-audience)" 'plain {{ text }}' \
  -H 'x-goog-pubsub-message-id: r-1' -H 'x-goog-pubsub-subscription-name: projects/p/subscriptions/raw' \
  -H 'x-goog-pubsub-publish-time: 2026-12-10T09:13:55.749Z' -H 'kind: created')
[ "$s" = 204 ] && ok "204" || bad "unwrapped: $s"
[ "$(cat "$W/raw.out" 2>/dev/null)" = "plain { { text }}|created|r-1" ] && ok "data and metadata from headers" || bad "raw saw: $(cat "$W/raw.out" 2>/dev/null)"

step "8 logs"
grep -qF "$TOK" "$W/serve.log" && bad "a token in the logs" || ok "no token in the logs"
grep -q 'reason="bad_aud"\|reason=bad_aud' "$W/serve.log" && ok "reason codes at debug" || bad "no bad_aud reason in the log"

step "9 SIGTERM"
kill -TERM "$SERVE_PID"
if wait "$SERVE_PID"; then ok "exit 0"; else bad "exit $?"; fi
SERVE_PID=
