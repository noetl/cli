# A webhook service on Cloud Run with `noetl serve`

This guide runs `noetl serve --webhooks` as a small, single-purpose HTTP
service. The playbooks are baked into the image, secrets come from Secret
Manager, and the service reads and writes Postgres. It is **not** distributed
NoETL: there is no server, worker or queue. Each request runs one playbook on
the local runtime, inside the container, and the response is that playbook's
result.

The same image runs anywhere a container runs (Cloud Run, Kubernetes, a VM,
podman on a laptop). Cloud Run is the reference here because it shapes a few
defaults.

> Nothing in this repository builds in the cloud, publishes an image or
> deploys. You build the image yourself, push it to your registry, and deploy
> it with your own credentials.

## 1. Write the playbooks

A webhook route is a playbook with `metadata.expose.webhook`. See the README
section "Webhooks with `noetl serve --webhooks`" and `examples/webhook/`:

| Example | Route | Auth | What it does |
|---|---|---|---|
| `order_status.yaml` | `POST /hooks/orders/status` | bearer | answers from the body (no I/O) |
| `order_events_hmac.yaml` | `POST /hooks/orders/events` | HMAC + timestamp | a signed event (provider-style) |
| `record_lookup_postgres.yaml` | `POST /hooks/records/lookup` | bearer | reads a row from Postgres |
| `order_event_postgres.yaml` | `POST /hooks/orders/record` | HMAC + timestamp | upserts a row and answers with it |

Rules worth knowing before you deploy:

- Every route has its own auth (`bearer` or `hmac`). `auth.kind: none` is
  never served off loopback.
- `input_schema` is required and closed at the top level. The body becomes
  typed `workload` values, and `{{` in it is defanged.
- Bind values as Postgres parameters (`params:`) and never splice them into
  SQL text.
- Make writes idempotent (upsert by a natural key). Senders retry, and an
  HMAC timestamp window bounds replays but does not stop them.
- Keep routes synchronous on Cloud Run (the default): the caller waits for
  the result, up to the route's `timeout` (at most 120 s). `mode: async`
  routes exist (`202` and `GET /hooks/tasks/<id>`), but see CPU and
  filesystem below.

Check the playbooks locally first. `--check` resolves every route credential,
and `--offline` skips that step:

```bash
noetl serve --check --webhooks --no-mcp --no-agents --playbooks ./playbooks
```

## 2. Build the image

The Dockerfile has a `serve` target:

- it runs as non-root user 10001;
- the playbooks are copied read-only to `/app/playbooks`;
- `PORT=8080` is set;
- the entrypoint is `noetl serve --webhooks --strict --no-rescan --no-mcp --no-agents --playbooks /app/playbooks`.

The build runs `noetl serve --check --offline`, so a playbook that cannot be
served fails the build.

```bash
podman build --target serve --build-arg PLAYBOOKS=path/to/playbooks -t noetl-serve:1 .
# or: docker build --target serve --build-arg PLAYBOOKS=path/to/playbooks -t noetl-serve:1 .
```

`PLAYBOOKS` is a directory inside the build context. It defaults to
`examples/webhook`, the demo routes, so always pass your own directory. Point
it at a directory that holds only playbooks: everything in it is copied into
the image (`PLAYBOOKS=.` would copy the whole build context, including any
local `.env` file). The plain `docker build .` target is still the CLI image,
unchanged.

What the flags mean in the container:

| Flag | Why |
|---|---|
| `PORT` (env) | Cloud Run sets it. `noetl serve` then listens on `0.0.0.0:$PORT`. |
| `--webhooks --no-mcp --no-agents` | Only `/hooks/*`, `/healthz` and `/readyz` are served, so no `--token-file` is needed. |
| `--strict` | The service refuses to start if a playbook cannot be served or a route credential does not resolve, so a bad revision never takes traffic. |
| `--no-rescan` | The playbooks are scanned once at startup. They are baked in and never change. |
| `--trust-proxy 1` (when a route sets `rate_limit.per_caller_per_minute`) | Cloud Run's front end appends the client address to `X-Forwarded-For`; per-caller limits then count clients, not the front end. Without it every caller shares one bucket, which anonymous traffic can drain. Behind an external Application Load Balancer the load balancer adds its own entry: check the header the service receives and count the proxies (typically 2). Leave it out where no proxy adds that header. |

To try it locally:

```bash
# one -e per route credential the playbooks declare (--strict checks them all)
podman run --rm -p 127.0.0.1:8080:8080 --read-only \
  -e NOETL_CREDENTIAL_ORDER_STATUS_HOOK="$(openssl rand -hex 24)" \
  noetl-serve:1
curl -s localhost:8080/readyz
```

`ci/webhook_e2e.sh` does this end to end against a real Postgres, in a podman
pod:

- the image runs as uid 10001 on a read-only rootfs;
- a signed write is read back from Postgres;
- unsigned and stale requests are refused;
- no secret appears in the logs;
- SIGTERM drains cleanly.

### Baking a bundle instead of loose YAML

`noetl compile` turns the playbooks into one verified file (`app.noetl`):
its manifest pins every member by sha256, so the image carries exactly the
code that was reviewed. Serve it with `--bundle` (repeatable) or drop bundles
into a directory and pass `--plugins-dir`:

```bash
noetl compile playbooks/order_status.yaml -o app.noetl
mkdir -p empty
noetl serve --check --webhooks --no-mcp --no-agents --playbooks ./empty --bundle app.noetl
```

In the image, copy `app.noetl`, create the empty directory
(`RUN mkdir -p /app/empty`), and change the entrypoint to
`noetl serve --webhooks --strict --no-rescan --no-mcp --no-agents --playbooks /app/empty --bundle /app/app.noetl`
(`/app/empty` an empty directory: bundles are served alongside the
playbook directory, which is still scanned). The bundle is verified once at
startup and served from memory; an invalid bundle stops startup, so
`/readyz` only answers once every bundle is loaded. Replacing the file takes a
restart. `--check` checks a bundle's routes, credentials and playbooks the
same way as loose YAML, from the copy the bundle carries.

## 3. Secrets

Every secret is a credential alias. `auth: orders_db` or
`credential: order_events_db_hook` is read from
`NOETL_CREDENTIAL_<ALIAS>` (upper case). The value is one of:

- **the secret itself**, from a Cloud Run secret mounted as an environment
  variable (`--set-secrets NOETL_CREDENTIAL_ORDERS_DB=orders-db:latest`);
- **a reference** that `noetl` fetches from Secret Manager with the service
  account's credentials (ADC, the metadata server on Cloud Run):
  `gsm://<project>/<secret>` (the `latest` version), or
  `gsm://projects/<project>/secrets/<secret>/versions/<version>` to pin one.

For both, the service account needs `roles/secretmanager.secretAccessor` on
the secrets.

What each kind of secret looks like:

- **Route secrets** (bearer tokens, HMAC keys) must be at least 16
  characters.
- **Postgres credentials** are JSON:
  `{"host": "...", "port": 5432, "user": "...", "password": "...", "database": "...", "sslmode": "verify-full", "sslrootcert": "system"}`.

How secrets are handled at runtime:

- **Refresh.** Route secrets given as `gsm://` references (or in a
  credentials file) are re-read in the background every 60 s, and `gsm://`
  values are cached for `NOETL_GSM_CACHE_TTL_SECS` (default 300 s), so a new
  `latest` version is picked up without a restart. A secret mounted as an
  environment variable (`--set-secrets`) is fixed for the life of the
  instance: rotating it takes a new revision.
- **Rotating an HMAC secret.** Add the new secret version. Set
  `previous_credential` to an alias that holds the old one. Switch the
  sender. Then remove `previous_credential` in the next revision.
- **Values stay out of output.** Secret values are never logged, and the
  secret scrubber redacts them from run output.

## 4. Postgres

Use Cloud SQL over private IP, or any Postgres the service can reach. For a
private IP, connect the Cloud Run service to the VPC with Direct VPC egress or
a connector. Set `sslmode` in the credential JSON (`require`, or
`verify-full` with `sslrootcert`). Connection pools live as long as the
process. Size them with `NOETL_PG_POOL_MAX` and `NOETL_PG_POOL_IDLE_SECS`, and
keep `instances × pool size` under the database's connection limit.

## 5. Deploy

An example deploy, run by you with your own project, registry and service
account:

```bash
gcloud run deploy orders-webhooks \
  --image REGION-docker.pkg.dev/PROJECT/REPO/noetl-serve:1 \
  --service-account orders-webhooks@PROJECT.iam.gserviceaccount.com \
  --set-env-vars NOETL_CREDENTIAL_ORDER_EVENTS_DB_HOOK=gsm://PROJECT/order-events-hook \
  --set-env-vars NOETL_CREDENTIAL_ORDERS_DB=gsm://PROJECT/orders-db \
  --concurrency 4 --timeout 30 --cpu 1 --memory 512Mi \
  --min-instances 0 --max-instances 3 \
  --allow-unauthenticated   # the routes carry their own auth; or keep IAM and front it
```

Settings that matter:

- **Concurrency.** Set `--concurrency` to `noetl serve --max-concurrent`
  (default 4). Overload then gets the service's own `503` ("all run slots are
  busy") instead of queueing inside Cloud Run.
- **Timeout.** Set the request `--timeout` above the longest route
  `timeout`.
- **CPU.** Request-based CPU allocation is fine for synchronous routes: no
  work continues after the response. An async route keeps running after its
  `202`, which request-based allocation throttles: use "CPU always
  allocated" (instance-based billing) or keep the route sync.
- **Health checks.** Use `/readyz` as the startup probe and `/healthz` as the
  liveness probe. Both are unauthenticated and say nothing about the routes.
- **Shutdown.** On SIGTERM the server stops accepting connections and drains
  in-flight runs for up to `--shutdown-grace` (default 8 s, under Cloud Run's
  10 s).
- **Filesystem.** The container filesystem is in memory and per instance.
  A sync route with the default `persist: none` stores nothing; request bodies
  are never logged. Async tasks (and sync routes with `persist`) live in
  memory or in a `--task-db` file under `/tmp`, so they are per instance and
  lost on scale-in or redeploy: a poll may reach another instance and get
  `404`. Use them on a single instance, or keep routes sync. Polling
  (`GET /hooks/tasks/<id>`) needs `--token-file` off loopback, so the
  webhooks-only setup above answers it with `403`.

## 6. Operate

- **Logs.** One line per request: route, status, latency and request id.
  A failed run's error is logged only at `RUST_LOG=noetl=debug`, because
  tool errors can quote request values.
- **Statuses.**
  - `401` auth (one generic answer)
  - `413`/`415`/`400`/`422` for the body
  - `503` busy, draining, or a credential that does not resolve
  - `504` timeout (the run finishes in the background)
  - `500` playbook failure (detail only with `expose_errors: true`)
- **Idempotency keys** (`expose.webhook.idempotency`) are remembered per
  instance (memory, or a `--task-db` under `/tmp`), so on several instances a
  retry can still run twice: keep the upsert keyed by the event id.
- **Pub/Sub push.** To receive Pub/Sub messages instead of third-party
  webhooks, see `docs/pubsub-push-cloud-run.md` (`format: pubsub_push`,
  `auth.kind: google_oidc`).
- **Not supported yet:**
  - rate limits
  - structured (`--log-format json`) logs

  Senders that need exactly-once processing should use upserts keyed by
  their event id.
