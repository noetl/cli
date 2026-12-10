# Pub/Sub push to `noetl serve` on Cloud Run

This guide delivers Google Cloud Pub/Sub messages to a playbook. A **push
subscription** POSTs each message to a `noetl serve --webhooks` route, with
an OIDC token that Google signs for a service account you choose. The route
checks the token (`auth.kind: google_oidc`), decodes the push envelope
(`format: pubsub_push`), runs the playbook on the message, and answers with
an ack or a nack.

Read `docs/webhook-service-cloud-run.md` first: building the `serve` image,
secrets, Postgres and the Cloud Run settings are the same.

> Nothing in this repository builds in the cloud, publishes an image or
> deploys. The commands below are for you to run with your own project and
> credentials. `PROJECT`, `PROJECT_NUMBER`, `REGION` and the service URL are
> placeholders.

## 1. The route

`examples/pubsub/order_events_pubsub.yaml`:

```yaml
metadata:
  expose:
    webhook:
      path: orders/events                       # POST /hooks/orders/events
      format: pubsub_push
      auth:
        kind: google_oidc
        service_accounts: [orders-push@PROJECT.iam.gserviceaccount.com]
        audience: https://orders-webhooks-abc123-uc.a.run.app/hooks/orders/events
      timeout: 30
      input_schema:                             # checks the decoded message data
        type: object
        required: [order_id, status]
        properties:
          order_id: { type: string }
          status: { enum: [received, paid, shipped, cancelled] }
```

The playbook gets typed values, with every string defanged (`{{` becomes
`{ {`) and nothing template-rendered:

| Workload key | Value |
|---|---|
| `workload.message.data` | the message data: decoded JSON when it parses, else the text |
| `workload.message.attributes` | the attributes (strings) |
| `workload.message.message_id` | the message id |
| `workload.message.publish_time` | the publish time (RFC 3339, as sent) |
| `workload.message.ordering_key` | the ordering key, when set |
| `workload.message.delivery_attempt` | the delivery attempt (only with a dead-letter topic) |
| `workload.subscription` | `projects/PROJECT/subscriptions/NAME` |

**The token.** A request is accepted only with a valid Google ID token:
an RS256 signature from Google's keys, `iss` `accounts.google.com`, an
unexpired `exp` and `iat` (60 s skew), `aud` equal to the route's audience,
`email_verified: true`, and an `email` in `service_accounts`. The audience is
`audience` when set. Otherwise it is `--public-url` followed by
`/hooks/<route>`. It is never read from the request's `Host` header. Use the
same value for `--push-auth-token-audience` below. If you leave that flag
out, Pub/Sub uses the push endpoint URL, which matches the default only when
the endpoint uses the same URL as `--public-url`. A Cloud Run service has two
`run.app` URLs (and maybe a custom domain); a mismatch answers `401` with
reason `bad_aud` on every push.

**Acks.** Pub/Sub treats `102`, `200`, `201`, `202` and `204` as an ack.
Anything else is a nack, and the message is redelivered with backoff.

| Outcome | Status | Pub/Sub |
|---|---|---|
| the run finished | `204` | ack |
| a redelivery of a message that already ran | `200` (replayed, no run) | ack |
| the run failed | `500` | redelivered |
| timeout | `504` | redelivered |
| busy, draining, or the keys cannot be fetched | `503` / `429` | redelivered |
| a redelivery while the first run is still going | `409` | redelivered later |
| a bad token | `401` | redelivered (fix the setup) |
| a malformed envelope | `400` | redelivered until dead-lettered |
| data against `input_schema` | `422` | redelivered until dead-lettered |

**Idempotency.** Pub/Sub delivers at least once. A `pubsub_push` route keys
on the message id (scoped by subscription) by default. A redelivery of a
message whose run finished is acked without running again; a failed run
releases its key, so the redelivery runs. The ids live per instance (in
memory, or in a `--task-db` file under `/tmp`), so with several instances a
message can still run twice: keep the playbook's writes idempotent too (the
example upserts by order id).

Routes must be `mode: sync`: a `202` would ack the message before the run,
so a failed run would never be redelivered.

## 2. Service accounts

```bash
# The identity Pub/Sub signs push tokens for (the route's service_accounts).
gcloud iam service-accounts create orders-push \
  --project PROJECT --display-name "Pub/Sub push to orders-webhooks"

# Whoever creates the subscription needs to act as that account.
gcloud iam service-accounts add-iam-policy-binding \
  orders-push@PROJECT.iam.gserviceaccount.com \
  --member "user:you@example.com" --role roles/iam.serviceAccountUser

# Let the Pub/Sub service agent mint OIDC tokens for the account.
gcloud iam service-accounts add-iam-policy-binding \
  orders-push@PROJECT.iam.gserviceaccount.com \
  --member "serviceAccount:service-PROJECT_NUMBER@gcp-sa-pubsub.iam.gserviceaccount.com" \
  --role roles/iam.serviceAccountTokenCreator
```

## 3. Deploy

Build the `serve` image with `--build-arg PLAYBOOKS=examples/pubsub` (or your
own directory), push it to your registry, then deploy:

```bash
gcloud run deploy orders-webhooks \
  --image REGION-docker.pkg.dev/PROJECT/REPO/noetl-serve:1 \
  --region REGION \
  --service-account orders-webhooks@PROJECT.iam.gserviceaccount.com \
  --set-env-vars NOETL_CREDENTIAL_ORDERS_DB=gsm://PROJECT/orders-db \
  --concurrency 4 --timeout 90 \
  --no-allow-unauthenticated
```

Then let the push identity invoke the service:

```bash
gcloud run services add-iam-policy-binding orders-webhooks --region REGION \
  --member "serviceAccount:orders-push@PROJECT.iam.gserviceaccount.com" \
  --role roles/run.invoker
```

With `--no-allow-unauthenticated`, Cloud Run's front end checks the same
token before the request reaches the container. The route checks it again,
so the route stays protected if the service is ever opened up, and the
`service_accounts` list also refuses other identities that have
`run.invoker`. Cloud Run accepts the token when its audience is the service
URL or a URL under it, so `.../hooks/orders/events` works.

Check the setup with one test publish (below) before relying on it. A
service account's token in `Authorization` reaches the container intact.
Cloud Run replaces the signature with `SIGNATURE_REMOVED_BY_GOOGLE` for a
user account's token and for a token sent in `X-Serverless-Authorization`.
The route refuses such a token: every push then gets `401`, and the debug
log says `reason="signature_removed"`. If you see that, check in one place
only. Either deploy with `--allow-unauthenticated` and let the route check
the token, or remove `google_oidc` from the route and rely on Cloud Run IAM.

To default the audience instead of writing it in the playbook, append
`--public-url` to the image's entrypoint and drop `audience`:

```bash
gcloud run services update orders-webhooks --region REGION \
  --args=--public-url=https://orders-webhooks-abc123-uc.a.run.app
```

The image build runs `noetl serve --check --offline` without
`--public-url`, and that check refuses a `google_oidc` route with neither.
Add the same `--public-url` to the check line in the Dockerfile, or keep
`audience` in the playbook.

## 4. The push subscription

```bash
gcloud pubsub topics create orders --project PROJECT
gcloud pubsub topics create orders-dead-letter --project PROJECT

gcloud pubsub subscriptions create orders-push \
  --project PROJECT \
  --topic orders \
  --push-endpoint https://orders-webhooks-abc123-uc.a.run.app/hooks/orders/events \
  --push-auth-service-account orders-push@PROJECT.iam.gserviceaccount.com \
  --push-auth-token-audience https://orders-webhooks-abc123-uc.a.run.app/hooks/orders/events \
  --ack-deadline 60 \
  --min-retry-delay 10s --max-retry-delay 600s \
  --dead-letter-topic orders-dead-letter \
  --max-delivery-attempts 5
```

- `--ack-deadline` is how long Pub/Sub waits for the answer. Keep it above
  the route's `timeout`, and Cloud Run's `--timeout` above both. A run that
  outlives the deadline is redelivered while it still runs. It gets `409`
  until the first run finishes, then `200` (the idempotency key). Each `409`
  counts toward `--max-delivery-attempts`, so a long run can get its message
  dead-lettered even though it succeeds.
- `--push-no-wrapper` (and `--push-no-wrapper-write-metadata`) send the raw
  data instead of the envelope. For those, set `pubsub: {wrapper: none}` on
  the route. The message id, publish time, subscription and ordering key
  then come from the `x-goog-pubsub-*` headers. Only attributes named in
  `pubsub.attribute_headers` are kept: an attribute header cannot be told
  apart from any other header. Without write-metadata there is no message
  id, so there is no idempotency key.

Test it:

```bash
gcloud pubsub topics publish orders --project PROJECT \
  --message '{"order_id": "AB-1042", "status": "paid"}' --attribute kind=order
```

## 5. Dead letters

Without a dead-letter topic, Pub/Sub redelivers a message that keeps
failing until it expires (`--message-retention-duration`, 7 days by
default). This includes a malformed message or one whose data fails
`input_schema`, which will never succeed. With `--dead-letter-topic` and
`--max-delivery-attempts` (5 to 100), the message moves to the dead-letter
topic after that many nacks. The route then also sees
`workload.message.delivery_attempt`.

The Pub/Sub service agent needs to publish to the dead-letter topic and to
acknowledge on the source subscription:

```bash
SA=serviceAccount:service-PROJECT_NUMBER@gcp-sa-pubsub.iam.gserviceaccount.com
gcloud pubsub topics add-iam-policy-binding orders-dead-letter \
  --project PROJECT --member "$SA" --role roles/pubsub.publisher
gcloud pubsub subscriptions add-iam-policy-binding orders-push \
  --project PROJECT --member "$SA" --role roles/pubsub.subscriber

# Something must hold the dead letters, or they are dropped:
gcloud pubsub subscriptions create orders-dead-letter-hold \
  --project PROJECT --topic orders-dead-letter --message-retention-duration 7d
```

Delivery attempts are counted approximately, and only when a dead-letter
topic is set. Inspect dead letters with
`gcloud pubsub subscriptions pull orders-dead-letter-hold --limit 10`. After
fixing the cause, republish them to `orders`.

## 6. Operate

- **Logs.** One line per request (route, status, latency). A bad token logs
  only its reason code (`bad_aud`, `expired`, `email_not_allowed`, ...) at
  `RUST_LOG=noetl=debug`, never the token or its claims.
- **Keys.** Google's JWKS (`https://www.googleapis.com/oauth2/v3/certs`) is
  fetched at startup and kept for its `Cache-Control: max-age`. A token with
  an unknown `kid` refetches it, at most every 30 s. If Google cannot be
  reached, the keys already held keep working for 6 h past their expiry.
  With no usable keys at all, requests get `503`, which Pub/Sub retries
  (anyone can see that status, so it shows whether the keys are healthy).
- **Captured tokens.** A token is not bound to the request. Whoever holds
  one can send any number of new messages, with new ids and any data, to
  every route that accepts its audience, until it expires (an hour). It
  can also claim a message id Pub/Sub has not delivered yet (ids are roughly
  sequential) with other data, and the real message then gets `422` until
  it is dead-lettered. Idempotency only stops a repeat of the same message. So never log
  `Authorization` headers (`noetl serve` does not), give each route its own
  audience (the default `<public url>/hooks/<route>` does), and keep Cloud
  Run IAM in front where you can.
- **Crashes.** A message whose run was going when an instance stopped is
  redelivered and runs again: a key still pending is not kept across a
  restart (also with `--task-db`).
- **Ordering.** With an ordering key, Pub/Sub pushes one message per key at
  a time and waits for the ack. A route that answers slowly slows that key.
