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
- `auth: <alias>` on a tool still reads the local credential store only; it
  does not fall back to a `keychain:` entry yet.

See `examples/keychain/keychain_local.yaml`.
