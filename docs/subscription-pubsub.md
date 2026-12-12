# Pub/Sub `publish` and `extend` in a local playbook

`kind: subscription` with `source: pubsub` runs noetl-tools' `SubscriptionTool`,
the code the worker runs, as one bounded step. Since noetl-tools 6.4.0 it has
two more operations next to `poll`, `ack`, `nack` and `term`:

| operation | REST call | purpose |
|---|---|---|
| `publish` | `topics:publish` | publish one message or a batch |
| `extend` (aliases `modify_ack_deadline`, `lease_extend`) | `subscriptions:modifyAckDeadline` | keep the lease of an `ack: defer` poll alive (or release it with `0`) |

The full contract (every validation rule, response shapes, error redaction) is
noetl-tools' [`docs/subscription-pubsub.md`](https://github.com/noetl/tools/blob/main/docs/subscription-pubsub.md).
This page is what the CLI adds. A runnable playbook is
[`examples/pubsub/publish_extend_ack.yaml`](../examples/pubsub/publish_extend_ack.yaml).

```yaml
- step: emit
  tool:
    kind: subscription
    source: pubsub
    operation: publish
    project: my-project          # short names need it; a full path does not
    topic: orders                # required; no `subscription` for a publish
    data: { order_id: 42 }
    attributes: { kind: order.created }
    ordering_key: customer-7

- step: keep_lease
  tool:
    kind: subscription
    source: pubsub
    operation: extend            # or modify_ack_deadline / lease_extend
    project: my-project
    subscription: orders-worker
    ack_ids: "{{ drain.ack_ids }}"   # from an earlier `poll` with `ack: defer`
    ack_deadline_seconds: 120        # 0..=600; 0 releases for redelivery
```

## Keys the local runtime reads

The CLI's `Tool::Subscription` model (and `noetl validate`) knows these keys
besides the NATS / Kafka / timer ones. A key outside the list is reported as
ignored locally (a `--strict` run refuses it).

| key | used by |
|---|---|
| `project` | any Pub/Sub operation, for a short `topic` / `subscription` name |
| `topic` | `publish` (required) |
| `data`, `data_encoding` (`utf8`, `utf-8`, `text`, `json`, `base64`) | `publish`; exclusive with `messages` |
| `attributes` (at most 100, string values), `ordering_key` | `publish` |
| `messages` (1 to 1000 entries of `{data, attributes, ordering_key, data_encoding}`) | `publish` |
| `subscription` | `poll`, `ack`, `nack`, `term`, `extend`; **not** `publish` |
| `ack_ids`, `ack_id` (merged), `ack_deadline_seconds` (`0..=600`) | `extend` (`ack_deadline_seconds` is required there); `ack_ids` / `ack_id` also `ack`, `nack`, `term` |
| `timeout_ms` | `publish` (default 30 s) and `extend` (default 10 s), each capped at 600 s; `poll` is capped at 5 s |
| `endpoint`, `auth` | as for `poll`; see below |

String values are rendered once and typed like the worker's command builder, so
`ack_ids: "{{ drain.ack_ids }}"` becomes an array. A numeric-looking string
becomes a number (`attributes: { k: "007" }` sends `7` and is rejected, because
attributes must be strings).

## Connection and auth

- With no `endpoint`, `PUBSUB_EMULATOR_HOST` is used when set, else the real API
  (`pubsub.googleapis.com`) with Application Default Credentials or an `auth:`
  alias naming a stored `{"token": ...}` credential
  (`noetl credential`).
- An `http://` `endpoint` (or `PUBSUB_EMULATOR_HOST`) is an emulator: **no
  `Authorization` header is ever sent**, even with `auth:`.
- Any other `https` endpoint needs a token in `auth:`; ambient credentials are
  never sent to it.

## Retries: a publish is never repeated

A `publish` that times out, fails after the connection was made, answers 5xx,
408 or 499, or returns a malformed 2xx body may already have been committed.
noetl-tools reports it as `ToolError::AmbiguousSideEffect`, which its retry
engine never retries, so a step `retry:` block cannot publish the message twice.
The CLI has no retry loop of its own (`retry:` is handed to noetl-tools as
`ToolConfig.retry`), so the rule holds locally too. Connect failures, definitive
4xx rejections and configuration errors keep their usual classification, and
`extend` / `ack` keep their retries (they are idempotent).

If you retry a publish yourself, make consumers idempotent, for example by
deduplicating on an attribute.

## Bundles

`noetl compile` records `subscription` in `capabilities.tools`. The capability
check is by tool kind only: the topic, subscription and endpoint are not
host-checked (see [bundle-capabilities.md](bundle-capabilities.md)).

## `noetl subscribe` and a failed in-drain ack

noetl-tools 6.4.0 no longer fails a Pub/Sub `poll` when its own acknowledge
fails: the batch comes back un-acked with `ack_ids` and an `ack_error`. A
`noetl subscribe` loop still processes those messages and logs a warning
(`in-drain ack failed`); they will be delivered again, so keep the dispatched
playbook idempotent.

## Testing

- `cargo test --test pubsub_publish_extend_local`: the CLI's keys, rendering and
  retry behaviour against an in-process mock of the REST API.
- `tests/pubsub_emulator_local.rs` runs publish -> poll -> extend -> ack through
  `noetl run` against a real emulator. It skips unless `PUBSUB_EMULATOR_HOST` is
  set; the module docs show how to start one with podman:

```sh
podman run -d --rm --name noetl-pubsub-emu -p 127.0.0.1:8681:8085 \\
  gcr.io/google.com/cloudsdktool/google-cloud-cli:emulators \\
  gcloud beta emulators pubsub start --host-port=0.0.0.0:8085 --project=noetl-test
PUBSUB_EMULATOR_HOST=127.0.0.1:8681 cargo test --test pubsub_emulator_local -- --nocapture
podman stop noetl-pubsub-emu
```

