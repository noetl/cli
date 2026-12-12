# Root `keychain:` in local mode

`noetl run -r local` resolves a playbook's root `keychain:` the way the
distributed runtime does (server `services/credential.rs` +
`secrets/resolver.rs`, worker `keychain_namespace.rs`), so a playbook that
uses `{{ keychain.<alias>.<field> }}` runs unmodified.

## When and how an alias resolves

An alias is resolved lazily, the first time a step references
`keychain.<alias>` (in its tool, `when`, `set`, `next`, loop or deprecated
`case:`), and once per run. The order is the server's:

1. **A stored credential named `<alias>`.** Locally that is the local
   credential store: `NOETL_CREDENTIAL_<ALIAS>`, else the credentials file
   written by `noetl credential set <alias>`. A `gsm://` value is read from
   Secret Manager. This works even with no `keychain:` entry, as on the
   server.
2. **The `keychain:` entry named `<alias>`:**

| Entry | Resolves to |
|---|---|
| `credential: <ref>`, no `provider:` | `<ref>` is rendered (`{{ workload.x }}` works) and read from the local credential store |
| `provider: gcp` + `map: {key: <path>}` | `{key: <secret>}`; each path is rendered, then read from Google Secret Manager with Application Default Credentials |
| `provider: gcp`, no `map:` | the one secret named by `name` (a string) |
| `provider: aws` / `azure` / `vault` / `k8s` | **not available locally** (see below) |
| neither `provider:` nor `credential:` | **unresolvable**, as on the server (`kind`, `endpoint`, `method`, `headers` and `data` on an entry are not read) |

A Secret Manager path is `projects/<p>/secrets/<s>[/versions/<v>]`,
`<project>/<secret>`, or a bare secret name in the project from
`GOOGLE_CLOUD_PROJECT` / `GCP_PROJECT` / `CLOUDSDK_CORE_PROJECT`. Values are
cached in memory for the run (never on disk).

A stored value that is a JSON object is the credential object, with a `data`
object unwrapped (the server's `structured_or_string`):
`{"type": "bearer", "data": {"token": "…"}}` gives `{{ keychain.api.token }}`.
Any other value is a string, used as `{{ keychain.api }}`.

`residency: strict` with a `region` is checked against `NOETL_SERVER_REGION`
(and `allowed_regions`) before anything is fetched, as on the server.

## `auth: <alias>` on a tool

A credential alias named by a tool, not a template, also falls back to a
root `keychain:` entry: `auth:` / `credential:` on `kind: postgres`, `auth:`
(bare alias or block `credential:`) on `kind: mcp`, `auth:` on
`kind: subscription`, and on `kind: http` both
`auth: {type: bearer|api_key|basic, credential: <alias>}` and the bare
`auth: <alias>`. The order is:

1. the local credential store (`NOETL_CREDENTIAL_<ALIAS>`, then the
   credentials file; a `gsm://` value is dereferenced), unchanged: a stored
   credential always wins;
2. the `keychain:` entry whose `name` is the alias, in the playbook's own
   root `keychain:`, resolved exactly as for `{{ keychain.<alias> }}` above
   (rendered `credential:`, `provider: gcp`, residency, once per run, shared
   by all fan-out branches).

An alias in neither fails the step with an error naming both places. A
`keychain.<alias>` variable alone is never used as the credential: a
sub-playbook does not send its parent's resolved entry unless it declares an
entry of that name itself, and a workload key named `keychain` is not a
credential. The resolved value is registered with the secret scrubber like
any other.

### Recipe: per-tenant Postgres credentials

```yaml
workload:
  tenant_code: acme

keychain:
  - name: tenant_db
    credential: "pg_{{ workload.tenant_code }}"

workflow:
  - step: start
    tool:
      kind: postgres
      auth: tenant_db
      command: SELECT current_database()
```

Store one credential per tenant (a DSN or a postgres JSON object):

```bash
export NOETL_CREDENTIAL_PG_ACME='postgresql://app:secret@db-acme:5432/acme'
noetl credential set pg_globex   # credentials file; the value may also be gsm://projects/<p>/secrets/<s>
noetl run -r local tenant.yaml                          # connects with pg_acme
noetl run -r local tenant.yaml --set tenant_code=globex # connects with pg_globex
```

`auth: tenant_db` is not in the local store, so the `tenant_db` entry
resolves it to `pg_acme` (or `pg_globex`). Storing a `tenant_db` credential
locally overrides the entry for every tenant.

### `kind: http` basic auth and bare aliases

`type: basic` sends `Authorization: Basic base64(user:password)`, from either
inline fields (rendered, so they can come from the keychain) or a credential:

```yaml
keychain:
  - name: billing_api
    credential: "billing_{{ workload.env }}"

workflow:
  - step: start
    tool:
      kind: http
      url: https://billing.example.com/v1/invoices
      auth: { type: basic, credential: billing_api }
    next: [ { step: inline } ]
  - step: inline
    tool:
      kind: http
      url: https://billing.example.com/v1/status
      auth:
        type: basic
        username: svc-reporting
        password: "{{ keychain.billing_api.password }}"
```

The `credential:` value may be a JSON object `{"username": .., "password": ..}`
(also under `data`), a `user:password` string, or, when the block sets
`username:`, just the password (the whole value, `:` included). A block
`username:` wins over a stored one. Setting both `password:` and
`credential:` is an error.

A bare `auth: <alias>` lets the stored value pick the header:

| Resolved value | Header |
|---|---|
| a plain string | `Authorization: Bearer <value>` |
| `{"type": "bearer", "token": ..}` | `Authorization: Bearer <token>` |
| `{"type": "basic", "username": .., "password": ..}`, or the pair without `type` | `Authorization: Basic ..` |
| `{"type": "api_key", "value" (or "key"): .., "header"?: ..}` | `<header, default X-API-Key>: <value>` |
| `{"token": ..}` without `type` | `Authorization: Bearer <token>` |
| a `google_oauth` document | refused: use `auth: {type: google_oauth, credential: <alias>}` |
| any other JSON object or `type` | refused |
| other text starting with `{` or `[` (a JSON array, or a truncated / malformed document) | refused, never sent as a bearer token |

A `{"type": .., "data": {..}}` envelope is read as its `data` object with the
outer `type`. Both forms resolve through the store-then-keychain order above.
The password, the base64 token and the whole `Basic ..` / `Bearer ..` header
value are registered with the scrubber; errors never print them.

## Errors

The local runtime behaves like the worker with `NOETL_KEYCHAIN_STRICT=1`: an
alias that does not resolve fails the step that references it, with an error
naming the alias and where to set it. It never renders an empty credential or
leaves `{{ keychain.* }}` as text.

An entry the local runtime cannot resolve (`aws`, `azure`, `vault`, `k8s`, or
no `provider:`/`credential:`) is a `local_runtime` finding at load time, which
`--strict` (or `NOETL_LOCAL_STRICT=1`) refuses before any step runs. Store the
value with `noetl credential set <alias>` instead (it then wins, as a stored
credential does on the server), or run the playbook with
`--runtime distributed`.

## Secret safety

A Secret Manager value (each string leaf) is registered with the run's secret
scrubber; a value from the local credential store is registered with the
store's own policy (secret-named keys such as `password` / `token` and DSN
passwords, not hosts or user names). Registered values are replaced by
`[REDACTED]` in stdout, stderr, `--json`, events, sinks and local state.
Errors name aliases, keys and
secret paths, never values.

## Differences from distributed mode

- Secret Manager values are trimmed of surrounding whitespace (the server keeps
  them byte for byte).
- The worker injects `keychain.*` into tool templates only; locally a step's
  `when`, `set`, `next` and loop also see it. Avoid copying a keychain value
  into `set:` if the playbook must also run distributed.
- An unresolved alias is always an error (the worker's
  `NOETL_KEYCHAIN_STRICT=1`).

## Not in local mode

- `scope` (`local`/`global`/`shared`), `auto_renew` and the server's keychain
  cache table: the value lives for the run only.
- Non-GCP providers and the cross-region broker (`no_broker_fallback`).
- `auth: {type: google_oauth, credential: <alias>}`, agent `auth:` and
  provider `auth:` aliases read the local credential store only.
- The bare http `auth: <alias>` is a local convenience (noetl-tools'
  `AuthConfig` is a block): for a playbook that must also run distributed,
  write the block (`type: bearer` / `basic` / `api_key`).

See `examples/keychain/keychain_local.yaml`.
