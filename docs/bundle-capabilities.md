# Bundle capabilities

`noetl compile` records in the manifest what a bundle's playbooks use:

- `capabilities.tools`: every tool kind.
- `capabilities.hosts`: every literal host of a `kind: http` `url`, of a
  `kind: mcp` `endpoint` (or `url`) URL, and of a `kind: python`
  `script.source.type: http` URL (`source.endpoint`, else `script.uri`), also
  when `type` is a template that may render to `http` (a literal `gs://` URL
  or file path then records nothing). A templated or host-less URL records
  `*`.
  For `kind: object_store` it is the exact storage host, when the playbook
  fixes it (see [Object storage](#object-storage)); never `*`.

`noetl bundle inspect` shows both. When a playbook runs from a bundle, each
step is checked on the host side against that declaration:

- the step's tool kind;
- for `kind: http`, for `kind: mcp` with an `endpoint` URL and for a
  `kind: python` script loaded from an `http` source, the URL's host after
  templates are rendered;
- for `kind: object_store`, the host the request goes to and any local file
  the step uses, after the credential is resolved.

`kind: python` is a capability of its own (`--allow-tool python`). Like
`shell`, it runs arbitrary code. A python script loaded from a `file` source
is refused in a bundle, by `noetl compile` and at run time, because a bundle
does not carry script files. Put the code in `code:` instead.

| Mode | Default for | Effect |
|---|---|---|
| `enforce` | `noetl serve`, `noetl subscribe` | refuse the step: `capability denied: …` |
| `warn` | `noetl run` | print each problem once per bundle (up to 1024 per process), then run |
| `off` | | no checks |

To choose a mode, pass `--capabilities off|warn|enforce` or set
`NOETL_BUNDLE_CAPABILITIES`. The flag wins over the variable, and the
variable wins over the command's default. When the effective mode differs
from the default, or extra tools or hosts are allowed, the command prints
one line on startup saying where the setting came from. That includes a
service environment turning `serve` down to `warn` or `off`.

How invalid values are handled:

- `run`, `exec`, `serve` and `subscribe` stop with an error if
  `NOETL_BUNDLE_CAPABILITIES` is invalid (unless `--capabilities` is
  given, which ignores the variable).
- Other entry points that run bundles without configuring capabilities
  default to `warn`, and enforce if the variable is invalid.

To widen a bundle without rebuilding it, pass `--allow-tool KIND` and
`--allow-host HOST`. Both are repeatable.

- `--allow-tool` must be a known tool kind.
- `--allow-host` must be a bare host name or IP address, without a scheme,
  port, userinfo or path, or `*` to allow every host. It is normalized the way URLs are (lowercase, punycode, IPv6
  in brackets, no trailing dot).

## Object storage

`noetl compile` records the storage host of a `kind: object_store` step when
literal keys fix it: `storage.googleapis.com` for GCS, the regional S3 host
(with the bucket, when it is part of the host name), or the host of a literal
`endpoint`. Otherwise it records nothing and prints a warning naming the
step: a needed key is a template, or S3 has neither `endpoint` nor `region`.
Allow such a host with `--allow-host`.

At run time the check covers the host actually used, including an endpoint
that comes from the credential, `STORAGE_EMULATOR_HOST` or
`AWS_ENDPOINT_URL`. The tool never follows redirects.

`file_path` and `auth.service_account_file` must be inside the playbook's
data directory (for a bundle, the directory of the `.noetl` file) after
symlinks are resolved. `enforce` refuses the step before any request, `warn`
reports it. There is no flag to allow another directory. The path is checked
just before the tool opens it, so this does not protect against another
process that swaps a link in between.

## Limits

The host list is a check on the first request of `http` steps, on `mcp`
endpoints and on `object_store` steps. It is not a network sandbox.

- **Redirects.** Only the rendered URL is checked. The http tool follows
  redirects, so a declared host can redirect anywhere.
- **mcp steps without an endpoint.** A step with only a `server:` name, or
  an empty endpoint, resolves to `NOETL_MCP_<SERVER>_ENDPOINT` or
  `NOETL_MCP_URL` where it runs. That URL is not host-checked. Any other
  endpoint is checked; one that does not parse as a URL needs `*`.
- **Ports and schemes** are not part of a host entry. Declaring `localhost`
  allows every port on it.
- **Other network access is gated only by tool kind.** Once `agent`,
  `provider`, `subscription`, `postgres`, `auth`, `sink`, `duckdb` or
  `rhai` is declared, its endpoints, brokers, connections and SQL
  (including duckdb httpfs, `ATTACH` and `COPY`) are not host-checked.
  `shell` and `python` can do anything the process can. A python `gcs`
  source is gated by the kind only.
- **Plugins.** A bundle may call `plugin://name` children. They run with
  their own manifest's capabilities, and the calling bundle's manifest does
  not list them. To see what a bundle reaches, review the plugins
  installed where it runs.
- **Loose YAML** is never checked.
- A manifest host `*` allows any host. Review templated URLs before you
  trust such a bundle.
- **Not recorded:** credential aliases, filesystem paths and environment
  variables are not in the manifest, so they are not checked (except the
  local files of `object_store` steps, above).

## Upgrading from noetl 9.20 or older

Before 9.21, `noetl compile` recorded hosts only for `kind: http`. A bundle
built with 9.20 or older that has a `kind: mcp` step with a literal
`endpoint:` declares no host for it, so `noetl serve` and `noetl subscribe`
(which enforce by default) refuse that step, and the error names the noetl
that built it. (A development build stamps the previous release's version,
so the hint can also appear for a bundle built from unreleased code.) Recompile such bundles with 9.21 or newer (and re-sign them),
or pass `--allow-host <host>` or `--capabilities warn` until you do.

A bundle compiled with 9.21 or newer declares what it uses. The checks catch a manifest
that understates its playbooks (edited, or built elsewhere). Together with
signed bundles (#175), they let an operator approve a bundle by its
manifest, within the limits above.
