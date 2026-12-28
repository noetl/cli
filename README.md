# NoETL CLI

[![Crates.io](https://img.shields.io/crates/v/noetl.svg)](https://crates.io/crates/noetl)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://opensource.org/licenses/Apache-2.0)

NoETL workflow automation CLI - Execute playbooks locally or orchestrate distributed server-worker pipelines.

## Installation

`noetl` package installs **two equivalent commands**:

- `noetl` (full name)
- `ntl` (short alias)

Both binaries run the same CLI and are interchangeable.

### Via Cargo

```bash
cargo install --bins noetl
```

This builds without the embedded DuckDB engine, which keeps the build to a few
minutes. The pre-built binaries (Homebrew, APT, the GitHub release tarballs)
all ship *with* it, so this only affects `cargo install`. To match them:

```bash
cargo install --bins noetl --features duckdb-integration
```

That compiles DuckDB from its C++ amalgamation and takes considerably longer.
Without it, `noetl iap` (whose workspace/state ledger is a local
`state.duckdb`), the `sink: duckdb:` target, and `kind: duckdb` / `ducklake`
playbook steps report a rebuild hint instead of running.

### Via Homebrew (macOS)

```bash
brew tap noetl/tap
brew install noetl
```

### Via APT (Ubuntu/Debian)

```bash
echo 'deb [trusted=yes] https://noetl.github.io/apt jammy main' | sudo tee /etc/apt/sources.list.d/noetl.list
sudo apt-get update
sudo apt-get install noetl
```

### Via GitHub Release Tarball

```bash
# Example: Linux x86_64
VERSION=9.1.0
curl -L -o /tmp/noetl.tgz "https://github.com/noetl/cli/releases/download/v${VERSION}/noetl-v${VERSION}-linux-x86_64.tar.gz"
tar -xzf /tmp/noetl.tgz -C /tmp
sudo install -m 0755 /tmp/noetl /usr/local/bin/noetl
sudo install -m 0755 /tmp/ntl /usr/local/bin/ntl
```

### Verify Install

```bash
noetl --version
ntl --version
```

## Quick Start

Create a simple playbook:

```yaml
# Valid for NoETL server 4.x. Run: noetl run hello.yaml
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: hello_world
  path: examples/hello_world
workflow:
  - step: start
    tool:
      kind: shell
      command: "echo 'Hello from NoETL!'"
    next:
      - step: end
  - step: end
    tool:
      kind: noop
```

Run it:

```bash
noetl run hello.yaml
```

## Features

- **Local Playbook Execution** - Run workflows without server infrastructure
- **HTTP Actions** - Make REST API calls with automatic pagination
- **Conditional Flow** - `next` arcs with `when`, step `set`, loops and tool pipelines, as on the server
- **Playbook Composition** - Call sub-playbooks for modularity
- **Legacy Server/Worker Cleanup** - Stop processes left by the old Python server/worker (the server and worker themselves are `noetl-control-plane` / `noetl-worker`)
- **Database Management** - Initialize and validate schemas

## Usage

Check version:
```bash
noetl --version
```

### Local Execution

```bash
# Run playbook locally
noetl run playbook.yaml

# Pass variables
noetl run playbook.yaml --set env=prod --set version=v2.5.5

# Verbose output
noetl run playbook.yaml --verbose

# Refuse playbooks with dialect warnings (see below)
noetl run playbook.yaml --strict
```

#### One playbook language

`noetl run --runtime local` and the server read the same playbook language.
The CLI parses and validates every playbook (and every sub-playbook it loads)
with the server's own parser, the `noetl-orchestrate-core` crate, before any
step runs. The local runtime then executes it with the server's semantics:

| Construct | Local runtime |
|---|---|
| `workload:` keys | Visible as `k`, `workload.k` and `ctx.k`, as on the server. An override (`--set k=v` or `--set workload.k=v`, a sub-playbook's `input`) replaces the default under all three |
| `next:` as a step name, a list of names, a list of `{step, when?, args?}` targets, or a router `{spec: {mode}, arcs: [{step, when?, set?}]}` | Routed as on the server. A router uses `spec.mode`, otherwise the step's `spec.next_mode`, otherwise `exclusive`. Target `args` are merged into the context as plain keys (`k`, and `ctx.k`; there is no `args.k`) |
| step `set:` and arc `set:` | Applied. `ctx.x`, `iter.x` and `step.x` write `x`, and any other key is written as-is. Step `set` sees the step result as `output` |
| `loop:` (sequential) | Runs every item, binding `<iterator>`, `iter.<iterator>`, `iter._index`/`_index` and `iter._total`/`_total`. The step result is the list of iteration results |
| `loop.spec.mode: parallel` | Runs sequentially, with a warning |
| `loop.spec.mode: cursor` | Refused at load time (needs the distributed runtime) |
| numeric `loop.spec.max_in_flight` and `loop.spec.frame.*` fields | Each may be a number or a template string (`max_rows: "{{ workload.batch }}"`). On the server, only `frame.max_rows` and `frame.row_concurrency` are read (rendered when a cursor loop starts). `max_in_flight`, `max_seconds`, `max_bytes`, `lease_seconds` and `heartbeat_seconds` are "parsed but not yet enforced by the orchestrator; a templated value is accepted but not validated" (an `ignored_field` warning). The local runtime reads none of them |
| a tool pipeline (`tool: [ {name, kind, ...}, ... ]`) | Tasks run in order. Each label's result is visible to later tasks, and the step result is `{label: result}`. Task `set` is scoped to the step |
| tool `eval:`, tool `spec.policy` | Refused at load time (worker flow control) |
| `kind: shell` `command:` | One process, as on the worker ([noetl/tools#126](https://github.com/noetl/tools/pull/126)). A multi-line `command` runs as one script, so a variable, `cd` or function from one line is visible on the next |
| `kind: shell` `cmds:` (CLI spelling) | A string is one process, like `command:`. A list runs one process per entry, in order, and stops at the first failure. Setting both `command` and `cmds` is a load-time error |
| `kind: shell` `cwd:` / `env:` / `timeout_seconds:` / `shell:` / `capture:` | Passed to noetl-tools' `ShellConfig` for every process. `cwd` is rendered; a relative path resolves against the playbook's directory (like DuckDB and sink paths), `~` expands. `env` values are rendered and typed like the distributed renderer types them (surrounding whitespace kept while a value stays a string); numbers and bools become text, `null` (also a value rendering to `null` or blank) becomes `""`, an object or array (also JSON object / array text) fails the step. `timeout_seconds` kills each process after N s (on Unix its whole process group, so background jobs and pipelines it started die too) and fails the step with `Command failed with exit code: unknown (Execution timed out after N seconds)`. `shell` defaults to `bash` locally (noetl-tools' own default is `sh`). `capture: false` lets the process write straight to the CLI's stdout / stderr (not scrubbed; keep it off stdout with `--json`), and the result's `stdout` / `stderr` are `""`. `timeout_seconds` and `capture` may be templates (`"{{ workload.timeout }}"`), checked once rendered (a whole number; `true` / `false`) |
| `kind: http` `json:` / `form:` / `timeout_seconds:` / `follow_redirects:` / `response_type:` | Passed to noetl-tools' `HttpConfig` and rendered like `body:` (`json`) or `headers:` (`form` keys and string values). `json` is sent as JSON, `form` URL-encoded (numbers and bools as text, a field whose value renders to `null` or blank is dropped); at most one of `body` / `json` / `form`, else a load-time error. `timeout_seconds` overrides the 30 s client timeout. `follow_redirects: false` does not follow a 3xx (the CLI applies it with a client that does not follow redirects); the 3xx is then a non-2xx response and fails the step, as on the worker. `response_type`: `json` (default), `text` (the body stays a string) or `binary` (`{"base64", "size"}`). `timeout_seconds`, `follow_redirects` and `response_type` may be templates, checked once rendered |
| `kind: shell` result | The worker's `{exit_code, stdout, stderr}`, stdout / stderr as captured (not trimmed); for a `cmds:` list, the last process's. A failing process fails the step. See [Result shapes](#result-shapes-noetlcli133) |
| `kind: http` result | The worker's `{status_code, headers, data, body}` plus `status`, a local alias of `status_code`. Header names are lowercased. Sensitive values are shown as `[REDACTED]` (audit F17, at least the noetl-tools 6.4.1+ policy): names are compared lowercased with `_` read as `-`, and a header is sensitive when it is `set-cookie`, `set-cookie2`, `cookie`, `authorization`, `proxy-authorization`, `www-authenticate`, `proxy-authenticate`, `authentication-info`, `proxy-authentication-info`, `x-auth-token`, `x-access-token`, `x-refresh-token`, `x-session-token`, `x-csrf-token`, `x-xsrf-token`, `x-api-key`, `apikey`, `x-apikey`, `x-amz-security-token`, `x-goog-upload-url`, `mcp-session-id`, `session-id`, `sessionid`, `x-session-id` or `x-sessionid`; ends in `-token`, `-secret`, `-password`, `-api-key`, `-session-id` or `-authorization` after a non-empty prefix (`x-db-password`, `x-upstream-session-id`); or contains `token` or `secret` anywhere. Other values (`location`, `link`, ...) are scrubbed of the run's secrets. A non-2xx response fails the step, as on the worker. See [Result shapes](#result-shapes-noetlcli133) |
| `kind: http` `expose_response_headers:` (local only, deprecated) | Accepted and ignored: the result always carries the (redacted) `headers` now |
| `kind: duckdb` result | The worker's `{columns, rows, row_count}` for a `SELECT` / `WITH`, otherwise `{affected_rows}`. See [Result shapes](#result-shapes-noetlcli133) |
| `kind: http` `auth:` | `type: gcp` / `google` / `adc`, `bearer`, `api_key`, `basic` (`username` + `password`, or `credential:`) or `google_oauth`; or a bare `auth: <alias>` whose stored value picks the header. Aliases resolve from the local store, then the playbook's root `keychain:`. See [docs/keychain.md](docs/keychain.md#kind-http-basic-auth-and-bare-aliases) |
| `kind: postgres` | Runs noetl-tools' `PostgresTool`, the code the worker runs. The connection comes from the step's `connection_string:` (used as written, as on the worker), else its `auth:` (or `credential:`) alias in the local credential store, else the libpq `PG*` environment; see [`kind: postgres` locally](#kind-postgres-locally) |
| `kind: python` | Runs with the worker's noetl-tools `PythonTool` semantics: the same wrapper (`args` as globals and `input_data`, top-level `return`, legacy `main()`, the `result` global), environment, script loaders and result. A timeout kills the interpreter's whole process group on Unix. See [`kind: python` locally](#kind-python-locally) |
| `kind: subscription` | Runs noetl-tools' `SubscriptionTool`, the code the worker runs: one bounded operation (`operation: poll`, the default, returns `{count, messages, acked, ack_ids, …}` within `timeout_ms`, at most 5 s; `ack` / `nack` / `term` dispose the `ack_ids` of an `ack: defer` poll) against `source: nats`, `pubsub`, `kafka` or `timer`. `auth:` is a credential alias from the local credential store holding JSON (NATS `{"url", "user"?, "password"?, "token"?}`, Pub/Sub `{"token"}`); `password:` / `token:` naming a stored credential use it, as on the worker, else they are used as written. It is a step, not a listener: each run builds its source anew, so a `timer` poll returns one `tick: 1` (`immediate: true`, the default) or, with `immediate: false`, waits at most `timeout_ms` and returns nothing for a longer `every`. For a schedule or a long-lived subscription use `kind: Subscription` with `noetl subscribe` |
| tool `retry:` (on a tool or a pipeline task) | Parsed when the playbook loads, and a malformed block is a load-time error. It is handed to noetl-tools as `ToolConfig.retry` and applied by the noetl-tools retry engine ([noetl/tools#127](https://github.com/noetl/tools/pull/127)), the same one the worker uses. The CLI has no retry loop of its own. Ignored with a warning on `kind: playbook` and `kind: agent`, because a retry would start a second child execution |
| unknown keys | A warning naming the key path |
| a tool key the local tool does not read (`kind: shell` with `commmand:`, a worker-only field) | A `local_runtime` warning naming the key path and the keys the local tool reads. The server passes every tool key through to the worker, so only the local runtime can tell |
| root `keychain:` | Resolved when a step first references `keychain.<alias>`, in the server's order: a stored credential named `<alias>` (local credential store), else the entry's `credential:` (from the local store) or `provider: gcp` (`map:` or a single secret, via ADC). Values are scrubbed from all output. `aws` / `azure` / `vault` / `k8s` are a `local_runtime` finding (`--strict` refuses them); an alias that does not resolve fails the step. See [docs/keychain.md](docs/keychain.md) |
| step `spec.timeout`, `spec.on_error` | Not applied (the server ignores them too): one `local_runtime` warning each |
| step `spec.policy` / `spec.policy.admit` | Refused at load time, before any step runs (step admission policy is not implemented by the local runtime, nor by the server; use step-level `when:`). `spec.policy: null` is not refused ([#113](https://github.com/noetl/cli/issues/113)) |

**Shell migration note.** Up to CLI 8.0.x, the CLI split a multi-line `command:`
or `cmds:` string on newlines and ran each line as its own process, stopping
at the first failing line. That string now runs as one `bash` script, which is
what the worker does. Two things change:

- State carries over between lines (variables, `cd`, functions).
- A failing line no longer stops the step by itself. The step fails only if
  the script's last command fails.

To stop at the first failure, put `set -e` at the top of the script, or use a
`cmds:` list, where each entry is its own process.

#### Result shapes (noetl/cli#133)

The local runtime binds the step result of `kind: shell`, `kind: http` and
`kind: duckdb` as the worker's tool data, the object the server binds at step
level, so `{{ request.status_code }}`, `{{ query.rows }}` or
`{{ command.stderr }}` read the same on both runtimes:

| Tool | Step result | Local-only extras |
|---|---|---|
| `shell` | `{"exit_code": 0, "stdout": "...", "stderr": "..."}`; stdout and stderr exactly as captured (not trimmed); a `cmds:` list gives the last process's object | none |
| `http` | `{"status_code": 200, "headers": {...}, "data": <body>, "body": <body>}` | `status` (same value as `status_code`); sensitive header values shown as `[REDACTED]` |
| `duckdb` | `{"columns": [...], "rows": [{...}], "row_count": N}` for a `SELECT` / `WITH`, otherwise `{"affected_rows": N}` | none |

Each field is bound as `<step>.<field>` (`{{ cmd.stdout }}`,
`{{ req.headers['content-type'] }}`: a name with `-` needs the subscript,
as on the server, where `a.b-c` is a subtraction; `{{ q.row_count }}`), and `<step>.data`
is the whole object for shell and duckdb, and the response body for http
(`{{ req.data.id }}`, its own `data` field, as on the server). `<step>.result`
is the whole object as JSON text. A template renders trimmed as a whole, so
`"{{ cmd.stdout }}"` alone has no trailing newline; inside a longer string
the newline stays.

Up to CLI 9.23.x the local runtime bound different shapes:

- shell: the last process's stdout, trailing newlines trimmed (and a JSON
  stdout became the result object);
- http: `{status, body}` (plus `headers` with `expose_response_headers:
  true`), and a 4xx / 5xx response was a successful step;
- duckdb: the rows array for a `SELECT`, the literal `{"status": "ok"}`
  otherwise.

**Behaviour change: a non-2xx HTTP response fails the step**, as on the
worker (noetl-tools reports it as an error). The error starts with
`HTTP <code> response` and shows the tail of the response body, scrubbed of
the run's secrets (never the response headers). Handle it as on the server
(the step fails), with a tool `retry:` block, or by checking the API in a way
that answers 2xx. This includes a 3xx with `follow_redirects: false`.

Migration, old form → new form:

| Old | New |
|---|---|
| `S.result`, bare `S` (shell) | `S.stdout` (or `S.stderr`, `S.exit_code`) |
| `S.<field>` of a JSON stdout (shell) | read `S.stdout`, or return the document from a `kind: noop` step's `result:` |
| `Q[0]`, `Q.result`, `Q.result[0]` (duckdb) | `Q.rows`, `Q.rows[0]` |
| `Q.status` (duckdb, non-`SELECT`) | `Q.affected_rows` |
| `H.status` (http) | `H.status_code` (the alias still works locally) |
| branching on a 4xx / 5xx `H.status` | the step now fails: handle the failure as on the server |

Templates index arrays as on the server (`{{ Q.rows[0].n }}`,
`{{ Q.rows.0.n }}`, `{{ Q.rows | length }}`), and a `when:` guard reads a row
as `Q.rows.0.<column>`; or loop over `{{ Q.rows }}`.

`noetl dsl validate --runtime local` (and `noetl run`, as warnings) reports
each reference to an old form as a `local_runtime` finding, once per
referencing step and reference, for steps whose `tool:` is one shell,
duckdb or http tool without `loop:`; `--strict` refuses them. The check
reads `{{ }}` expressions and `{% %}` statement operands (`{% if cmd.result
%}`) alike. A name a template statement declares (a `{% for %}` target,
`loop`, a `{% set %}` / `{% with %}` name, a macro's name and parameters, a
call block's parameters, an imported name) is a template local inside its
scope, never a step's result: `{% for cmd in rows %}{{ cmd.order_id }}{%
endfor %}` is quiet, while `{{ cmd.order_id }}` after the loop is checked.
Destructuring targets (`{% set (cmd, n) = pair %}`) count too. A name assigned
in an `{% if %}` branch is a local after the `{% endif %}` only when every
branch, an `{% else %}` included, assigns it, and a call block's parameters
are not locals in its callable (`{% call(cmd) w(cmd.x) %}` checks `cmd.x`). A
workload key named like the step does not hide the
warning: the completed step's result replaces that workload key. A loop step's
result is the list of iteration results, so its references are not checked.
Neither are `steps.<step>` references: they read the envelope below, which
has the server's shape. That holds even for a shell, duckdb or http step
literally named `steps.<x>` (or `steps`): the namespace wins over it, so
`{{ steps.a.status }}` is never an old-shape finding for a step `steps.a`.

#### Step result aliases (noetl/cli#131)

A completed step's result is reachable the three ways the server's template
and guard context offers (orchestrate-core `build_context`), in templates,
`when:` guards, `next:` arc conditions, `loop.in`, `set:`, arc `set:` and
tool fields alike:

- `<step>.<field>`: the step's user data (the tool's data, a pipeline's
  `{label: result}` map flattened as on the server);
- `<step>.data.<field>`: the same data, for an object without its own `data`
  field (an object with one keeps it);
- `steps.<step>`: the envelope the server stores for the step, the worker's
  `call.done` result:

  ```json
  {"status": "COMPLETED",
   "context": {"result": {"status": "success",
                          "context": {"status": "success", "data": <tool data>,
                                      "stdout": "...", "stderr": "...", "exit_code": 0}}}}
  ```

  So `{{ steps.fetch.status }}` is `COMPLETED` (the envelope's, not a user
  field), `{{ steps.fetch.context.result.status }}` is `success`, and
  `{{ steps.fetch.context.result.context.data.id }}` is the raw tool data's
  `id`. `{{ steps.fetch.id }}` has no value on either runtime (a guard on it
is false, and a plain template renders it empty, like any name nothing
binds: chainable undefined, noetl/cli#130). The innermost
  `context` is the worker's `ToolResult`: `data` is the tool's data as the
  worker returns it (for http without the local `status` alias, with the
  same redacted header values as `<step>.headers`; for `kind: noop` its
  `result`; a python string result stays a string), and `stdout` / `stderr` /
  `exit_code` sit beside it for the tools whose worker result sets them
  (shell; python, with the script's printed output; http, with `exit_code: 0`
  and, for a JSON or text response, the response text as `stdout`; a
  pipeline, with its last task's). A pipeline's `data` is the worker
  `task_sequence`'s, `{label: <each task's raw tool data>}` (an http task
  without the `status` alias, a string task result still a string), which
  can differ from the step result `<step>`. The other kinds (`kind:
  playbook`, `wasm`, `agent`, `auth`, `sink`) have `{"status": "success",
  "data": <the result>}`, with the result's own type: a child playbook
  returning the string `"42"`, or a wasm module whose output is the JSON
  string `"true"`, stays a string (not the number or boolean its text reads as).
  A child playbook's `data` is always the selected child step's own recorded
  worker `data`, whatever its JSON type (object, array, number, boolean,
  string); the text result is only parsed when that step recorded no data.
  A `kind: playbook` call without `return_result: true` (omitted or
  false) is async on the server: the worker's `PlaybookTool` returns the
  start payload `{status, execution_id, path, async: true}`. Locally the
  call's result is that payload without the child `execution_id` (the
  child ran in-process), `{"status": "started", "path": "<the rendered
  path>", "async": true}`, so `<step>.status`, `<step>.data.path` and, in a
  pipeline, the task's value (`{{ <label>.status }}` in a later task,
  `<step>.<label>.status`) read it as on the server; the child's own result
  is not the call's. It is the envelope `data` too:
  `steps.<step>.context.result.context` = `{"status": "success", "data":
  {"status": "started", "path": "<the rendered path>", "async": true}}`.
  Left out, because they differ on every run or exist only on the
  server: the envelope's `context.command_id`, `context.call_index` and
  `context.error`, the stored-result reference `context.result.reference`
  (and everything below it), the tool's `duration_ms`, `error`,
  `child_execution_id` and `pending_callback`, and such an async
  `kind: playbook` call's `data.execution_id` (for a pipeline task,
  `data.<label>.execution_id`). A `steps.<step>` reference to one of them
  (through a loop entry only `steps.each.0.context.command_id`, the one
  such field a distributed loop entry has) is a `local_runtime` warning,
  and `--strict` refuses it; every other `steps.<step>` path is not. So is
  a result reference to the async call's `execution_id`:
  `<step>.execution_id`, `<step>.data.execution_id`, for a pipeline task
  `<step>.<label>.execution_id`, `<step>.data.<label>.execution_id`, the
  flattened `<step>.execution_id` (only when the server can flatten the
  pipeline map, i.e. no task, such as a `kind: noop` with `result: done`,
  returns a non-object), read from another step (a loop step's own
  `steps.<step>` entries and result list are not checked). Inside a step
  that contains an async `kind: playbook` call (its own `tool:` or any task
  of its pipeline, in a loop or not), every `{{ }}` reference with a path
  component named `execution_id` (`<label>.execution_id`,
  `output.execution_id`, `box.child.execution_id`, `x['execution_id']`,
  `rows[0].execution_id`), in any field of that step, is a `local_runtime`
  warning, whatever it names: the local runtime does not track where the
  async result is copied, so this is conservative (a bare `execution_id`
  is not checked here).
- A loop step's `steps.<step>` is the list the server stores, one
  `{"status": "success", "context": {"status": "success"}}` per iteration
  (the per-iteration `command_id` left out), without the iterations' data:
  `{{ steps.each.0.status }}`; the results themselves are `<step>`
  (`{{ each.0.<field> }}` in a guard).

Precedence follows the server's context: the `steps` namespace (present even
before any step completes) wins over a step named `steps` (or `steps.<x>`),
over a workload key `steps` (only `{{ workload.steps }}` reads it) and over
a parent playbook's steps in a sub-playbook; a `set:` key `steps` (`set:
{ctx.steps: ...}`, the server's persisted context, laid over everything) wins
over the namespace, and so do a transition's arc `set:` / target `args` key
`steps` until the target completes. Only that exact key does: a key
literally rooted at `steps.` (a workload key `steps.a`, a `set:` target
`ctx.steps.a`) is a separate top-level key on the server that never merges
into the namespace, so `{{ steps.a }}` reads step `a`'s envelope, not the
key. Locally a workload key `steps.a` binds only `{{ workload.steps.a }}`,
and a `set:` value is replaced by the envelope once step `a` completes (it
is readable as `steps.a` only before that). Such a key is not validated
(see Known differences). A step whose name is no dotted
identifier (letters, digits and `_`, not starting with a digit) has no
`steps.<name>` binding: the server's `steps.a.b` reads step `a`'s
envelope, and its `steps.my-step` is a subtraction. A dotted reference to
such a step (`steps.my-step.status`, `steps.1st.status`) is a
`local_runtime` warning recommending a rename, like the bracket form
`steps['my-step']`.
Templates and guards reach `steps.<step>.context.result.context.data` at
any depth, array indexes included. A bare `{{ steps }}` in a template is the
map of the bound envelopes (in a guard, and in the whole `{{ ctx }}`, the
server's whole namespace); before any step completes it is `{}`, as on the
server, so `{{ steps | length }}` is `0` and `steps is mapping` holds in the
first step too.

What the server rejects but the local runtime still runs prints a
`warning[dialect]:` line to stderr, naming the file and the step:

```
warning[dialect]: ./flow.yaml: step 'route': `case:` is rejected by the server and is deprecated in the local runtime; it will be removed in 10.0.0 (the next major release, after at least two 9.x minor releases of warnings). Use step `when:` and `next[].when:`
```

| Construct | Status | Locally | Write instead |
|---|---|---|---|
| `case:` | deprecated | still routes | step `when:` and `next: {arcs: [{step, when}]}` |
| step `vars:` | deprecated | still applied through 9.x; ignored from 10.0.0, as on the server | step `set:` |
| no step named `start` | deprecated | starts at `executor.spec.entry_step`, else `workflow[0]` | a `start` step |
| a step without `tool:` | deprecated | runs as `kind: noop` | `tool: {kind: noop}` |
| `next: [{when, then: [...]}]` | deprecated | runs as the equivalent router | `next: {arcs: [{step, when}]}` |
| step `input:` | deprecated | an alias of step `args:`; still binds `input.<key>` through 9.x | step `args:` |
| `provider`, `auth`, `sink`, `object_store` tool kinds, root `executor:` | CLI-only, not deprecated | supported | — (`noetl dsl validate --runtime distributed` reports these kinds as errors, and root `executor:` as an unknown-key warning, an error under `--strict`) |

**Deprecation timeline.** The deprecated constructs keep working, with the
warning, through 9.x. They will be removed in 10.0.0 (the next major release,
after at least two 9.x minor releases of warnings), in a separate,
owner-approved change. Unknown keys stay warnings until then.

- Warnings are suppressed in quiet mode (`--json`, and `noetl.run()` from the
  Python wheel). `noetl run` still prints its one `runtime: …` provenance
  line to stderr, so a stale context can never silently send a run elsewhere.
- `--strict`, or `NOETL_LOCAL_STRICT=1`, turns every warning into an
  `error[dialect]:` that refuses the playbook before its first step runs,
  sub-playbooks included.
- `noetl provider plan|drift|orphans|adopt` load the playbook with the same
  loader and report the same warnings (silenced by `--json`); `--strict` or
  `NOETL_LOCAL_STRICT=1` refuses them before any provider call.
- Entry step precedence: `--target` > a step named `start` >
  `executor.spec.entry_step` > `workflow[0]`.
- A `next:` value the grammar does not accept is a load-time error naming
  the step. So is a `next` target that names no step in the playbook.
- A key counts when it is present, even with an empty value (`case: ~` is
  still reported, because the server rejects it).
- Inside a `case:` (deprecated and local-only; the server rejects it), an
  unknown key follows the same rule as everywhere else: it is ignored, with a
  `warning[dialect]:` naming the step and its path (e.g. `case[0].els` beside
  `when` / `then`, or `case[0].then[1].whne` in
  `then: [..., {step: deploy, whne: ...}]`), and `--strict` /
  `NOETL_LOCAL_STRICT=1` turns it into an error before any step runs. A
  non-string key (`42:`, `true:`, `? [a, b]`) on a case entry, a `then:` map
  or a route is treated the same way: a warning shown as one-line YAML (e.g.
  `case[0].then.[a, b]`), never a parse error. Check these warnings: a
  misspelt `when` makes a route unconditional, and a misspelt `else` never
  runs.
- What a `case:` cannot mean is always a load-time error naming the step, the
  case index and the path, before any step runs, in quiet mode too: no
  condition or two of them on one entry (`when`, `rhai`, `when_rhai`), a
  scalar or keyless route, a legacy `{then: [...]}` route without `when`, an
  empty list (`then: []`, `then: {next: []}`, `then: [{next: []}]`,
  `else: []`), a `pipe` (even `pipe: ~`), or a route at any depth of `then:`
  / `else:` to a step the playbook does not have (`then: [{step: typo}]`).
  A `pipe` cannot move to `--runtime distributed` either, because the server
  rejects every `case:` block: rewrite the whole block in the canonical
  server syntax (step `when:` and `next: {arcs: [{step, when}]}` for the
  routing, the pipeline as a step `tool:` task list or its own steps).
  The JSON schema has no `case:`: it describes the shared grammar, which
  does not include it.
- A `case:` routes the step once: the first matching entry runs its `then:`,
  and an unmatched entry with an `else:` runs that `else:` (later entries are
  then not evaluated). Either way the step's own `next:` does not also run; it
  runs only when no entry matched and none took an `else:`.

#### `kind: postgres` locally

A `kind: postgres` step runs through noetl-tools' `PostgresTool`, the same code
the worker runs (`examples/postgres/pg_local.yaml` is a runnable example). The
CLI resolves only the connection:

1. `connection_string:` on the step, if set. It is used as written, as the
   worker's `PostgresTool` does (it returns `connection_string` as-is): it is
   not trimmed, and `auth:` / `credential:` and the explicit `host`, `port`,
   `user`, `password` and `database` beside it are ignored. `noetl dsl
   validate` names those ignored keys in a `local_runtime` finding (an error
   under `--strict`). An empty `connection_string:` is an error.
2. Otherwise the step's `auth:` alias, or `credential:` when there is no
   `auth:` key (the worker reads `auth` first, by key: an empty `auth: ""` is
   an error and does not fall back to `credential:`). The alias is read from
   `NOETL_CREDENTIAL_<ALIAS>` and then the credentials file (`noetl credential
   set <alias>`); when it is in neither, the playbook's root `keychain:` entry
   of the same name resolves it (see [docs/keychain.md](docs/keychain.md)).
   The value is one of:
   - a JSON object with the worker's field names: `db_host`/`host`,
     `db_port`/`port` (a number or a string), `db_user`/`user`,
     `db_password`/`password`, `db_name`/`database`/`dbname`, and the TLS
     keys `sslmode`, `sslrootcert`, `sslcert`, `sslkey`;
     flat, or nested as the server keychain stores it,
     `{"type": "postgres", "data": {"db_host": ...}}` (a `type` other than
     `postgres` / `postgresql` is refused);
   - a JSON object holding a whole DSN under `connection_string`, `dsn` or
     `url` (flat or under `data`; not mixed with separate connection fields,
     but TLS keys beside it override the DSN's own);
   - a DSN string (`postgresql://...`, `postgres://...` or libpq
     `host=... user=...`).

   A JSON object with none of these keys is an error naming the alias and the
   expected keys; it never falls back to `postgres@localhost`.
3. Only when the step has neither `connection_string:` nor an alias, the libpq
   environment: `PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`, `PGDATABASE`,
   `PGSSLMODE`, `PGSSLROOTCERT`, `PGSSLCERT`, `PGSSLKEY` (a blank variable
   counts as unset). The `PG*` variables are not
   read at all in cases 1 and 2.

   Unlike libpq, this includes the TLS variables: `PGSSLMODE`,
   `PGSSLROOTCERT`, `PGSSLCERT` and `PGSSLKEY` do **not** apply to a step
   that uses a credential alias or `connection_string:`. Put the TLS keys in
   the credential (JSON fields or the DSN) or in the connection string
   instead.

In cases 2 and 3, `host`, `port`, `user`, `password` and `database` set on the
step override the credential or the environment, as on the worker: by key
presence, so a set-but-empty value counts (`password: ""` drops the
credential's password). A DSN credential (a CLI-only shape; the worker's
keychain record is always the JSON fields) follows the same rule: it is the
base, and step fields override its parts (it is then rebuilt as key=value,
keeping only host, port, user, password, dbname and the TLS keys). Anything still
unset uses the tool's defaults: `localhost:5432`, user and database
`postgres`. The CLI passes the tool a quoted libpq key=value string, so a
password may contain any character. A DSN with no step overrides is passed
through unchanged.

`password:` and `connection_string:` on the step are rendered without
trimming (a value with no `{{` is not touched at all), so leading or trailing
spaces in a password survive. **Known divergence:** locally an explicit
`password:` is used literally, whereas the worker first looks it up as a
secret name (`ctx.get_secret(password)`) and uses the literal text only when
no such secret exists. Keep passwords in the credential, not on the step.

`schema:` is spliced unquoted into `SET search_path TO <schema>` by the tool,
so it must be a comma-separated list of plain identifiers
(`[A-Za-z_][A-Za-z0-9_$]*`) or double-quoted identifiers without an embedded
`"`; anything else is refused (a literal one at load, a template one at
dispatch) without showing the value. `as_objects:` is a boolean or a template
(`as_objects: "{{ workload.objects }}"`, as the server accepts); a template
must render to `true` / `True` / `false` / `False`.

TLS follows libpq's `sslmode` (noetl-tools' rustls connector, the same code
the worker runs). Give it in a DSN (`?sslmode=...&sslrootcert=...` or
`sslmode=... sslrootcert=...`), as JSON credential fields, or in `PGSSLMODE` /
`PGSSLROOTCERT` / `PGSSLCERT` / `PGSSLKEY` (only for a step with neither a
credential alias nor `connection_string:`, see above):

| `sslmode`     | connection                    | server certificate                         |
|---------------|-------------------------------|--------------------------------------------|
| *(none)*      | plaintext (unchanged default) | -                                          |
| `disable`     | plaintext                     | -                                          |
| `prefer`      | TLS if the server offers it, else plaintext | not checked                  |
| `allow`       | treated as `prefer`           | not checked                                |
| `require`     | TLS                           | not checked (`verify-ca` if `sslrootcert` is a file) |
| `verify-ca`   | TLS                           | chain to `sslrootcert`, any hostname       |
| `verify-full` | TLS                           | chain to `sslrootcert` + hostname          |

`sslrootcert` is a PEM file of trusted roots (or `system`: the bundled and OS
roots, the default for `verify-*` without it); `sslcert` + `sslkey` (PEM, both
or neither) add a client certificate. With no `sslmode` anywhere the
connection stays plaintext, as before. An unknown `sslmode`, or `sslcert`
without `sslkey`, is refused before connecting.

Behaviour change: `prefer` and `allow` used to connect in plaintext; they now
negotiate TLS whenever the server offers it. A failed TLS handshake (for
example a server certificate the client cannot parse) fails the step; it
does not fall back to plaintext. `allow` is treated as `prefer` (TLS first,
not plaintext first as in libpq).

For example:

```bash
# verify the server against your CA and its hostname
export NOETL_CREDENTIAL_APP_DB='postgresql://app:...@db.example.internal:5432/app?sslmode=verify-full&sslrootcert=/etc/noetl/pg-ca.pem'
# or as JSON fields
echo '{"db_host":"db.example.internal","db_user":"app","db_password":"...","db_name":"app","sslmode":"verify-full","sslrootcert":"/etc/noetl/pg-ca.pem"}' \
  | noetl credential set app_db
# encrypt without verifying the server (no CA at hand)
export NOETL_CREDENTIAL_APP_DB='host=db.example.internal user=app password=... dbname=app sslmode=require'
```

A Cloud SQL instance can also still be reached through the Cloud SQL Auth
Proxy (a plaintext `localhost` connection to the proxy, which does the TLS).
File paths (`sslrootcert` and friends) are not secrets and are shown in TLS
setup errors; passwords, DSNs and alias values
that are not valid aliases never appear in errors or output. Verbose output names
only the source: `connection_string`, the credential alias (after it validated
as an alias), or `step fields / PG* environment`.

Connection pools are reused across steps. All `kind: postgres` steps in the
process share one pool cache, keyed by a SHA-256 hash of the resolved
connection parameters (password and TLS options included, so two credentials
never share a pool; nothing is keyed or logged by the raw DSN). `noetl run`
drops its pools when the run ends (also on an error): idle connections
close, checked-out ones close when returned. `noetl serve` and
`noetl subscribe` keep them from run to run while they are up. The cache is
bounded by two environment variables, read once per process at the start of
the first run (for `noetl serve` / `noetl subscribe`, when the command
starts); changing them later has no effect:

| variable                  | default | meaning                                                     |
|---------------------------|---------|-------------------------------------------------------------|
| `NOETL_PG_POOL_MAX`       | `16`    | most pools kept (least recently used dropped first; >= 1)   |
| `NOETL_PG_POOL_IDLE_SECS` | `300`   | drop a pool unused for this many seconds (`0`: never; at most `31536000`, one year) |

An invalid value falls back to the default with a warning on stderr; an
idle time above one year is capped at `31536000` with a warning.

Idle expiry is lazy, not a timer: a pool idle past `NOETL_PG_POOL_IDLE_SECS`
is dropped the next time the cache is used, i.e. by the next postgres step in
the same process. Long-running `noetl serve` and `noetl subscribe` also sweep
the cache in the background about once a minute (every
`NOETL_PG_POOL_IDLE_SECS` if that is shorter), so idle pools are dropped
there even when no postgres step runs.

With noetl-tools 6.2.1 or later a reused connection starts with a clean
session: settings made on it (such as the `search_path` set from `schema:`),
temporary tables and open transactions do not carry over from an earlier step
or run.

- `params:` are bound positionally (`$1`, `$2`, ...), never spliced into the
  SQL. A YAML string param is rendered once (its `{{ }}` tokens substituted)
  and bound as text, byte for byte: it is never retyped, trimmed or parsed, so
  `"007"`, `""`, `"null"`, `"True"`, `"1.50"`, a number wider than 64 bits and
  a JSON text (whitespace, key order, `\u00e9` escapes, `{{ }}`, quotes and
  backslashes included) all reach the database exactly as written or as the
  variable holds them. That includes a variable with fields of its own (an
  object result `fetch.data` next to `fetch.data.id`): `"prefix={{ fetch.data }}"`
  or `"{{ fetch.data | string }}"` binds its exact JSON text, while
  `"{{ fetch.data.id }}"` reads the field (`| fromjson` parses the text when
  a template needs the data). Only a native YAML number, boolean or null keeps its
  type (`params: [42, true, null]`; a number binds as `bigint`); a YAML list
  or map binds as its JSON text. **Known divergence:** the server's command
  builder retypes rendered strings (`"007"` becomes the number 7, `"true"` a
  boolean, a JSON text an object), so on the worker the same param can bind
  with another type; the local runtime binds string params byte-exact. Cast
  in SQL (below) to get the same result on both. Template variables are strings, so
  `"{{ n }}"` is text even when the workload wrote `n: 3`. Cast in SQL where
  the server would infer another type: `$1::text::int`, `$1::text::jsonb`,
  `$1::text::uuid`. A bare `$1::jsonb` fails with "cannot convert between the
  Rust type `alloc::string::String` and the Postgres type `jsonb`". `jsonb`
  cannot hold a JSON `\u0000` escape (Postgres refuses it), so bind such
  payloads to a `text` column.
- The result is the tool's own shape, the worker's:
  `{"columns": [...], "rows": [{...}], "row_count": N}` when the statement
  returns rows (rows are arrays with `as_objects: false`), otherwise
  `{"affected_rows": N}`. The server decides, not the SQL prefix:
  `INSERT/UPDATE/DELETE ... RETURNING`, `VALUES` and `SHOW` return rows
  too. Row results of statements other than SELECT/WITH also carry
  `affected_rows`, equal to `row_count` (for RETURNING, the rows written).
  Since noetl 9.10.1 (noetl-tools 6.2.2). Read it as
  `{{ step.rows }}`, `{{ step.row_count }}` or `{{ step.affected_rows }}`.
- A `command:` with several `;`-separated statements and no `params` runs
  them in order. The leading statements go to the server as one batch (one
  implicit transaction: all or nothing); the last runs separately and commits
  on its own, so the step as a whole is not one transaction. Only the last
  statement produces the result, and it must not start with a comment, or its
  rows are not returned.
- A SQL error fails the step with the server's message and SQLSTATE, for
  example `relation "x" does not exist (SQLSTATE 42P01)`.

#### `kind: python` locally

A `kind: python` step runs with the semantics of the worker's noetl-tools
6.4.0 `PythonTool`. The CLI reproduces the tool's wrapper exactly, and a test
compares the two on the same scripts. It spawns the interpreter itself so that
it can run it in a process group of its own (see `timeout_seconds` below).

```yaml
- step: score
  tool:
    kind: python
    input:                       # or `args:`
      rows: "{{ fetch.rows }}"   # rendered typed: a list stays a list
      limit: 10
    env:
      API_TOKEN: "{{ keychain.scoring_api }}"
    timeout_seconds: 60
    code: |
      def main(rows, limit):
          return {"top": sorted(rows, key=lambda r: r["score"])[-limit:]}
```

The keys are `PythonConfig`'s, plus `retry:`. A misspelt key is a
`local_runtime` warning, and so is a misspelt key inside `script:` or
`script.source:`.

- **Code.** `code:`, or a `script:` block. If both are set, `code:` wins, as on
  the worker. `script.source.type` is `inline` (the default; the code is in
  `source.code`), `file` (the path in `script.uri`, relative to the
  playbook's directory), `gcs` (a `gs://` URL in `script.uri`, fetched with
  Application Default Credentials), or `http` (`source.endpoint`, else
  `script.uri`; `method` defaults to `GET` and `timeout` to 30 s; no
  credentials are sent). The `file`, `gcs` and `http` loaders are
  noetl-tools' own, and they run inside each attempt, so a `retry:` block
  retries a failed fetch, as on the worker. `source.auth` is accepted and
  unused, as on the worker. A
  source that cannot load (no code, an unknown `type`, a missing `uri`) is a
  load-time error unless a template decides it. Code (`code:` and
  `source.code`) and the other `script:` strings are rendered without a trim
  and typed the way the server types every config string: one that renders
  blank or `null` is unset (a blank `code:` falls back to `script`), one that
  reads as a number, boolean or JSON structure is refused, and a string keeps
  its surrounding whitespace, so code runs exactly as rendered.
- **Inside the script.** The wrapper reads `{args, variables, execution_id,
  step, server_url}` as JSON on stdin. Each arg is a global, and the whole
  map is `input_data`. A top-level `return` sets the result. If the code sets
  no `result` and defines `main(...)`, `main` is called with the matching
  args (all of them if it takes `**kwargs`), and an `async def main` is
  awaited. Locally, `variables` is the run's flat variables as strings
  (`workload.x`, `<step>.<field>`), without root `keychain:` values (the
  worker keeps keychain values out of `variables` too). Pass secrets through
  `env:` or `args:`. `execution_id` is `0`, `step` is `<cli-local>` and
  `server_url` is `""`.
- **`args:` / `input:`.** Values are rendered typed, the way the server builds
  a command, so a list or object stays structured. A step-level `args:` map
  is handed to the tool when the tool sets neither key, as on the worker.
- **`env:`** is rendered and typed like the shell `env:`, but each value must
  stay a string: the worker's `PythonConfig.env` is a string map and refuses a
  number, bool or null, so the step fails locally too. (A rendered value is
  typed the way the server types it, so a quoted `"8080"` or a blank value is
  refused as well; pass numbers in `args:`.) It is set after the inherited
  environment, which is filtered the way the worker filters it
  (`NOETL_SUBPROCESS_ENV_MODE`).
- **`python:`** is the interpreter. It defaults to `$PYTHON_PATH`, else
  `python3`. **`cwd:`** resolves like the shell `cwd:`: relative to the
  playbook's directory, with `~` expanded. Both may be templates.
- **`timeout_seconds:`** is a whole number or a template. When it passes, the
  CLI kills the interpreter's whole process group on Unix, so subprocesses the
  script started die too. (noetl-tools kills only the interpreter.) The step
  then fails with `Python script timed out (Execution timed out after N
  seconds)`.
- **Result.** The `result` value the script set (a string is stored as is).
  When it sets none (or `None`), the result is `{"stdout": ..., "stderr":
  ...}`. Read the fields as `{{ score.top }}`.
- **Failure.** A nonzero exit fails the step with `Python script exited with
  code N`, followed by the tail of the captured `stderr:` and `stdout:` (at
  most 40 lines or 4 KiB each). Secrets are scrubbed from the tails, as from
  every other output.
- **Bundles.** `python` is a capability of its own (`--allow-tool python`).
  A `file` source is refused in a bundle, because a bundle does not carry
  script files. The host of an `http` source (or of a source whose `type` is
  a template) is recorded and checked like a `kind: http` URL. See [docs/bundle-capabilities.md](docs/bundle-capabilities.md).

#### Credentials from Google Secret Manager

A local credential value can be a reference to a Google Secret Manager secret
instead of the secret itself. Put the reference where the value would go, in
`NOETL_CREDENTIAL_<ALIAS>` or the credentials file:

```bash
# long form: a specific version, or `latest`
export NOETL_CREDENTIAL_PG_MAIN=gsm://projects/my-project/secrets/pg_dsn/versions/latest
# short form: gsm://<project>/<secret>, always `latest`
echo gsm://my-project/api_token | noetl credential set api
```

- **Where it works:** everywhere the local runtime resolves a credential alias
  through the local store (`noetl_executor::local_credentials::resolve`):
  `kind: postgres` (`auth:` / `credential:`, as JSON or a DSN), http bearer
  / api_key / basic auth and bare `auth: <alias>`, agent sessions and their tool sources, `google_oauth` documents, and
  the other `auth:` aliases. The fetched payload replaces the value and is
  trimmed like any other credential, so it may hold any shape the alias
  normally holds.
- **Text only:** the payload must be valid UTF-8 text. A binary secret (for
  example a DER key or a keystore) fails with "the secret payload is not valid
  UTF-8 text"; store it base64- or PEM-encoded instead.
- **Not covered:** values that do not go through the local store, for example
  the JSON file `noetl subscribe --credential <file>` reads, step fields such
  as `connection_string:` or `password:`, and the libpq `PG*` environment.
- **Provider tools (`kind: provider`) do not use the local store at all.**
  This predates `gsm://` and applies to plain `NOETL_CREDENTIAL_<ALIAS>` and
  credential-file aliases too: the provider step's `auth:` block is handed to
  the shared provider tool as-is, and that tool looks a `credential:` alias up
  only in the tool context's secrets, which the local runtime leaves empty.
  So `type: bearer` / `basic` / `api_key` with `credential: <alias>` fails
  with "Credential '<alias>' not found in context", and `type: gcp_adc`
  ignores `credential:` and uses Application Default Credentials directly.
- **Single dereference:** a fetched payload that itself starts with `gsm://`
  is used as-is, never followed.
- **Validation:** project `[A-Za-z0-9._:-]` (no `..`), secret name
  `[A-Za-z0-9_-]{1,255}`, version `latest` or a number; anything else
  (including `/`, `?`, `#`, `%` or whitespace inside a segment, or extra
  segments) is an error naming the alias and the accepted forms.
  `noetl credential set` checks the reference when you store it, and `noetl
  credential list` shows such aliases with type `gsm` (without fetching them).
- **Authentication:** Application Default Credentials: `gcloud auth
  application-default login`, `GOOGLE_APPLICATION_CREDENTIALS`, or a service
  account on GCP (metadata server). The principal needs
  `roles/secretmanager.secretAccessor` on the secret, and the Secret Manager
  API must be enabled on the project. The endpoint is fixed
  (`https://secretmanager.googleapis.com`); no environment variable redirects
  it.
- **Caching:** values are cached in memory for `NOETL_GSM_CACHE_TTL_SECS`
  seconds (default `300`; `0` disables the cache), keyed by the full resource
  name, so the long and short forms share an entry. They are never written to
  disk or logged. The TTL may be at most `86400` (24 hours); a larger or
  non-numeric value is an error naming the variable, the alias and the
  reference. Expired entries are purged on every cache access, and at most
  256 entries are kept (oldest evicted first). Requests are HTTPS only,
  redirects are not followed, and a response body over 1 MiB is rejected while
  it is read.
- **Integrity check:** when the response carries the payload's CRC-32C
  checksum (`dataCrc32c`), the decoded payload is verified against it and a
  mismatch fails with "payload checksum mismatch; retry" (no value shown).
  Older secret versions without a checksum are accepted as-is.
- **Blocking:** on a cache miss, `resolve()` blocks the calling thread until
  the fetch finishes (timeouts: 10 s to obtain the ADC token, 15 s per
  request, 30 s overall). The fetch runs on its own thread and runtime, so
  this is safe from any context (plain thread, current- or multi-thread
  runtime, `LocalSet`, `spawn_blocking`, `block_in_place`); the known
  trade-off is that, called from an async task, it holds that executor thread
  for the duration of the fetch.
- **Errors** name the alias and the canonical reference, with a fixed hint
  per failure (no ADC or no token within 10 s, token rejected, permission
  denied, not found, version disabled, transient/retry). They never include
  the secret, the response body or the server's message.
- **Troubleshooting 403s:** the hint follows the reason code Secret Manager
  reports (the code itself is never shown):
  - *API not enabled*: enable `secretmanager.googleapis.com` on the project
    (`gcloud services enable secretmanager.googleapis.com --project
    <project>`). With user credentials this can be the ADC quota project
    rather than the secret's project.
  - *No usable quota project* (user ADC): set
    `GOOGLE_CLOUD_QUOTA_PROJECT=<project>`; you need
    `serviceusage.services.use` on that project. noetl sends the
    `x-goog-user-project` header **only** from that variable (an invalid
    value is silently not sent); it does not read `quota_project_id` from the
    ADC file. `gcloud auth application-default set-quota-project <project>`
    fixes this for tools that do read the ADC file, but not for noetl.
  - *Token scope*: the ADC token lacks the `cloud-platform` scope; re-run
    `gcloud auth application-default login`.
  - *Security policy*: the request was blocked by an organization security
    policy such as a VPC Service Controls perimeter; IAM roles cannot fix
    that, so ask the project administrator.
  - *Anything else*: grant `roles/secretmanager.secretAccessor` on the
    secret.
- **Malformed references:** a value that starts with `gsm://` but does not
  parse is never echoed back (it may be a mistyped secret): the error names
  the alias and the accepted syntax only, both at resolve time and in `noetl
  credential set`.
- **Known limitation:** the cache is filled after a fetch completes, so
  parallel steps that miss on the same reference at the same time each fetch
  it once (a duplicate read, not a wrong value).
- **Value scrubbing:** a fetched value is handed to the tool like any other
  local credential, and like any other it is registered with the run's
  secret value scrubber (the dereferenced value, not the `gsm://` reference):
  an endpoint that echoes it back under a non-sensitive key, or an error that
  quotes it, shows `[REDACTED]` in step results, verbose output, errors and
  the `noetl serve` task stores. See [Secret value scrubbing](#secret-value-scrubbing)
  for what that does and does not cover.
- **Live test:** with ADC and a secret whose value you know, it resolves
  the reference, checks the cache, and checks the error for a missing secret.
  Type the expected value at a silent prompt so it never appears on the
  command line or in shell history; the test never prints resolved values:

  ```bash
  export NOETL_TEST_GSM_REF=gsm://<project>/<secret>
  read -rs NOETL_TEST_GSM_EXPECT; export NOETL_TEST_GSM_EXPECT
  cargo test -p noetl-executor --test gsm_live -- --ignored
  ```

#### Secret value scrubbing

Key-name redaction (a `password` / `token` field masked wherever it appears)
misses a secret that comes back under an unrelated key: an endpoint that
echoes its bearer token as `{"echo": "<token>"}` or as a bare body, or an error
message that quotes a resolved credential. The local runtime therefore also
scrubs by **value**: every secret a run resolves or mints is registered for
that run, and each occurrence is replaced with `[REDACTED]` before the runtime
persists or prints anything. Key-name redaction stays in place as a second
layer.

**What is registered** (in memory only, never logged or persisted):

- every value `local_credentials::resolve` returns (env
  `NOETL_CREDENTIAL_<ALIAS>`, the credentials file, a dereferenced `gsm://`
  payload), and at the start of every run every `NOETL_CREDENTIAL_*`
  environment value (shell steps inherit the environment and could echo one);
  a `gsm://` reference itself is not a secret and is skipped;
- for a credential that is a JSON document (postgres fields, `{"type": ..,
  "data": {..}}`, `google_oauth`, ...), every scalar leaf whose **own** key
  names a secret: `password`, `passwd`, `pass`, `pwd`, `passphrase`,
  `passcode`, `pin`, `otp`, `secret`, `token`, `jwt`, `api_key` / `apikey`,
  `key` as a whole word (`private_key`, `access_key`, `secret_key`; not
  `monkey`), `credential(s)` as the whole key or its last word
  (`client_credentials`), `authorization`, `bearer`, `session`, `cookie`,
  `signature`, `assertion`, `dsn`, `connection_string`, `refresh_token`,
  `client_secret`, ... (keys are normalized: case, `_` / `-` / `.` and
  camelCase). Not keys ending in public metadata (`token_uri`, `token_type`,
  `token_endpoint`, `token_ttl`, `session_timeout`, `private_key_id`,
  `key_file`, ...), nor `ssl_key` / `sslkey` (libpq's key file path). Plurals
  count (`tokens`, `passwords`, `secrets`, `api_keys`, `keys`): every string of
  an array under such a key is registered. An OBJECT under a key
  (`credentials`, `secrets`, `private`, `data`) is a wrapper and does **not**
  make everything under it sensitive. Hosts, users, database and account names are **not**
  registered;
- the password of a postgres DSN (`postgresql://user:pass@host/db` or libpq
  `key=value`) and of any URL with `user:password@` (any scheme), found as the
  whole credential or as a string leaf; a step's rendered `password:` and
  `connection_string:`, `PGPASSWORD`, and the final connection string handed
  to the driver;
- minted tokens: Google ADC access tokens (`kind: auth`, `http` `type: gcp`,
  and the token the CLI uses to read Secret Manager for `gsm://`),
  `google_oauth` access tokens (cached ones included), and the identity
  provider token, client secrets and gateway session token of `noetl auth
  login`;
- `http` `bearer` / `api_key` / `basic` values and bare `auth: <alias>`
  values (for `basic` also the base64 `user:password` and the whole
  `Basic …` header value), and agent / mcp / provider `auth:`
  blocks (inline `token` / `password`; for `type: basic` the base64
  `user:password` pair);
- the content of `noetl subscribe --credential <file>` (whole and its
  sensitive leaves), for the lifetime of the command.

**Derived forms** registered with each value (when they differ from it): the
untrimmed value, the JSON-escaped form, the percent-encoded form with upper-
and lower-case hex (and the `+`-for-space variant; for a value with `*` or
`~`, also the `application/x-www-form-urlencoded` form, which keeps `*` and
encodes `~`), and the base64 in the
standard and URL-safe alphabets, padded and unpadded. A value over 512 bytes
(typically a whole credential document, whose sensitive leaves are registered
on their own) keeps only its plain and JSON-escaped forms.

**Matching:** one pass over the original text finds every occurrence of every
form, overlapping ones included; overlapping matches are merged and replaced
once, so two secrets that overlap leave a single `[REDACTED]` and no fragment,
and a marker is never rescanned. JSON is scrubbed structurally (strings,
numbers or bools whose text is a secret, object keys — kept unique as
`[REDACTED]`, `[REDACTED]_2`, ...), never as serialized text, so the output
stays valid JSON. JSON **text** (a shell step's stdout, a stored result) is
also scrubbed as raw text first, because parsing loses information (a
duplicate key keeps only its last value, an integer beyond 64 bits is
rewritten as a float): when the raw text holds a secret the parsed document
no longer shows, the text-scrubbed raw text is used (possibly invalid JSON,
never a leak).

**Where it applies:** the `RunOutcome` (playbook name and path, step result
values, final result, error and its whole cause chain; step **names** are
never rewritten), the `--json` envelope, every progress / `--verbose` line of
the runner (a response preview is scrubbed before it is cut at 200
characters), the top-level `Error:` line, panic messages, every `tracing` log
line the CLI's log subscriber writes, `sink:` targets (`file`, `duckdb`,
`gcs`: the written payload is scrubbed, and a rendered path / db / table /
bucket that holds a secret fails the step with "sink target contains a secret
value; refusing to write" instead of writing to a `[REDACTED]`-named place,
and while the scrubber is over capacity every sink fails with "secret
scrubber capacity exceeded; refusing to write";
the step data later steps see is unchanged), `--facts-out` and `--event-buffer`
records, `noetl serve` results and errors before they enter the task state,
the `--task-db` SQLite file, MCP / agent HTTP responses and callback bodies,
`noetl subscribe` dispatch errors (and so the spool's dead letters and log
lines), source build / poll errors, and `noetl auth login` output.

The `noetl subscribe` JSONL event trail: the error of a failed dispatch is
scrubbed inside the message's scope, before the runtime builds any event from
it, so the trail never receives it raw. The trail's file sink also scrubs
the payload of every event itself (defence in depth: `context` and `meta`,
which carry results, errors and messages; never the identifying fields
`execution_id`, `event_type`, `step`, `status`, timestamps and ids, so every
line still parses as an event and step names are never rewritten), but only
with what is registered when it writes: a message's own values are gone once
its dispatch finished, and the `--credential` file's values stay registered
for the whole command.

**Scope and lifetime:** a run opens a scope; long-lived processes open one per
task (`noetl serve`) or per dispatched message (`noetl subscribe`). A value
belongs to the scopes open when it was registered and is dropped (its buffer
zeroized) as soon as all of them have ended, so a busy `noetl serve` never
accumulates old tokens. Scrubbing applies every registered value, so
concurrent runs over-scrub each other (never under-scrub).

**Fail closed:** values of up to 1 MiB are registered, up to 4096 stored forms
and 32 MiB in total. A value that cannot be honoured (too large, or the
registry is full) does not slip through: while a scope that owns it is open,
every scrubbed output is replaced entirely by
`[REDACTED: secret scrubber capacity exceeded]`, and one warning (without the
value) is logged.

**What it does not cover:**

- data passed **between steps inside a run** is not scrubbed, on purpose: a
  later step may legitimately need a value an earlier one returned. Only the
  persistence and display boundaries above are;
- values the **caller** supplies are inputs, not resolved credentials: the
  `input` / args of a `noetl serve` task and its callback token are stored raw
  in `--task-db`, and the inbound messages of `noetl subscribe` are kept raw
  in the spool (replay needs the original message). Do not pass secrets as
  task input or in messages; name a credential alias (`credential:` /
  `gsm://`) in the playbook instead. The same goes for the token passed to
  `noetl provider drift` / `noetl provider adopt` with `--auth-token`: it is
  never registered, so if the upstream echoes it, it shows up in stdout and
  in `--facts-out`;
- secrets used only inside the tool library's own internals are not visible
  to the registry: the `get_gcp_token` rhai function, and the ADC token of the
  GCS object-store client behind `sink: gcs`;
- values shorter than **6** characters (after trimming) and whitespace-only
  values are not registered: scrubbing very short strings would wreck ordinary
  output. A secret transformed any other way (hashed, truncated, split,
  embedded in a larger base64 blob, re-encoded) is not recognised;
- a password that is a common word (`postgres`, `password`) is scrubbed
  wherever that word appears, so ordinary text (`postgres 16`) shows
  `[REDACTED]` too. A sink whose rendered path / db / table / bucket holds
  that word (`out/postgres.json`) is refused like any other target holding a
  secret. Use strong, random secrets;
- sink payloads are rewritten, not just masked: a number or bool whose text
  holds a secret becomes the string `"[REDACTED]"` (so a numeric column may
  turn into a string), and an object key holding a secret is renamed to
  `[REDACTED]`, then `[REDACTED]_2`, `[REDACTED]_3`, .. when several collide,
  so no value is dropped but the key names change;
- concurrent runs (`noetl serve` tasks, overlapping messages) scrub each
  other's values;
- `--facts-out` is scrubbed: a fact whose value legitimately equals a
  credential-derived value is written as `[REDACTED]`, and drift detection
  against that fact may then report a difference;
- while the registry is over capacity (see "Fail closed"), outputs are
  replaced entirely, not just their secrets;
- what a tool sends to its own destination (the request to the endpoint, an
  agent's model calls) is the tool's business, not output.

#### Checking playbooks: `noetl dsl validate`

```bash
noetl dsl validate playbooks/                          # what `noetl run` (local) accepts
noetl dsl validate --runtime distributed flow.yaml     # what the server accepts
noetl dsl validate --json --strict a.yaml b.yaml       # JSON verdicts, warnings as errors
```

Directories are walked for `*.yaml` / `*.yml` files whose `kind` is
`Playbook`. The command exits non-zero when any file is invalid.

#### Schema

`noetl schema` prints the JSON Schema of the shared grammar, generated from
the same core crate. Its `$id` is `https://noetl.ai/schema/v2/playbook.schema.json`.
The legacy URL `https://noetl.io/schema/playbook.schema.json` serves the same
file. A top-level `$schema:` key (for example, naming either URL) is a known
key of the shared grammar and is accepted without a warning.
`schema/playbook.schema.json` in this repository is that output, and
`tests/schema_guard.rs` keeps it in sync.

#### Known differences

Most of these are tracked as follow-ups: template parity ([#130](https://github.com/noetl/cli/issues/130)),
names the server binds in guards ([#132](https://github.com/noetl/cli/issues/132)) and the `case:` `else` routing
([#129](https://github.com/noetl/cli/issues/129)). Tool result shapes match the worker since
[#133](https://github.com/noetl/cli/issues/133) (see [Result shapes](#result-shapes-noetlcli133)), except
for the http `status` alias and the redacted sensitive header values. The server's result aliases,
`<step>.data` and the `steps.<name>` envelope, are bound since
[#131](https://github.com/noetl/cli/issues/131) (see [Step result aliases](#step-result-aliases-noetlcli131)),
without the envelope's nondeterministic and server-only fields (a reference to one is a `local_runtime`
warning).

- Templates render with the server's own minijinja renderer
  (`noetl-orchestrate-core`'s `TemplateRenderer`, noetl/cli#130): the same
  filters (`tojson`, `b64encode`, `default`, `length`, `keys`, `items`,
  `get`, ... and minijinja's built-ins), tests (`is defined`, `is number`,
  ...), `{% if %}` / `{% for %}` / `{% set %}`, comments and expressions, and
  chainable undefined (`{{ missing }}` renders `""`; up to CLI 9.26.x it
  stayed verbatim). A malformed template, or an unknown filter or test, fails
  the step. Remaining differences: the local context is built from the
  runtime's string bindings, so a value the runtime holds as text with no
  recorded type is read by its spelling (a JSON object / array text is the
  container, `true` / `false` a boolean, a canonical number a number;
  workload values and step result fields keep their own types); text with
  a `{{` or `{%` but no closing `}}` / `%}` is an error locally (the server
  passes it through as text); a templated tool field is still trimmed
  except where whitespace is data (secrets, `env:`, `json:`, `args:`, python
  code); `kind: postgres` params render every variable as its text, never
  retyped; and `when:` guards keep the local condition evaluator.
- Plain lookups resolve only names the local runtime binds: workload keys
  (`k`, `workload.k`, `ctx.k`; as on the server, a key literally named
  `workload` is only `workload.workload`, the bare `workload` staying the
  whole workload, an explicit empty `workload: {}` is bound as the empty
  `workload` object, and a key literally named `ctx` is the whole `ctx`),
  `set` / target-`args` keys, loop bindings and
  step results as `<step>.result`, `<step>.<field>` and, as on the server,
  (for an object result without its own `data` field) `<step>.data` /
  `<step>.data.<field>`. As on the server, an object result whose values
  are all objects (a pipeline's `{label: result}` map) also exposes each
  value's fields directly (`{t: {x: 1}}` gives `<step>.x` and
  `<step>.data.x`). `steps.<step>` is the server's stored envelope (see
  [Step result aliases](#step-result-aliases-noetlcli131)). Templates read
  both aliases as nested objects, so a bracket form (`fetch['data'].id`,
  `steps['fetch'].status`) and an indexed or computed subscript of the
  namespace (`steps.each[0].status`, `steps[name]`) resolve as on the
  server, and are checked like the dotted path they read. A `when:` guard is
  evaluated by the local condition evaluator, which binds them in dotted
  form only: there such a subscript is a `local_runtime` warning, and
  `--strict` refuses it; the warning suggests the dotted rewrite
  (`steps.each.0.status`; none for a computed subscript). A bracket form
  naming a step whose name is no dotted identifier (`steps['a.b']`,
  `steps['my-step']`: the local runtime binds no `steps.<name>` for it) is a
  warning everywhere, recommending renaming the step (letters, digits and
  `_`) or `--runtime distributed`. So is a
  `steps.<step>` read of an envelope field the local runtime leaves out
  (`context.command_id`, `context.call_index`, `context.result.reference`,
  the tool's `duration_ms`, an async `kind: playbook` call's or pipeline
  task's `execution_id`, ...; after a computed subscript such as
  `steps[target].context.command_id`, conservatively, as if it named any
  workflow step), a dotted `steps.<name>` reference to a step
  whose name is no dotted identifier (`steps.my-step`), and a step named `<other>.data`: locally its own fields win
  over `<other>`'s `data` alias in any completion order. A workload key, `set:`
  target or transition arg literally named `steps` or rooted at `steps.`
  collides with the server's `steps` namespace; the local runtime does not
  validate this (the server keeps such dotted keys separate from the `steps`
  object). Avoid such names. A name it does not
  bind is left as literal text, not an error, except in a `when:` guard:
  there `{{ name }}` / `{{ a.b }}` that nothing binds is undefined and renders
  empty, so the guard is false, as on the server. A guard also sees what the
  server's guard context adds, with the server's values: a bare
  `{{ <step> }}` (the step's result), `event.name` (`loop.done`) on a loop
  step's `next:`, `path` (`metadata.path`), the whole `ctx` / `workload`, and
  a path at any depth (array indexes included: `rows.0.id`, `loop_step.0.ok`);
  where a workload key has one of these names, the server's value wins, as in
  its context (`metadata.path` over a workload key or an earlier `set:`, a
  step's result over a workload key, a `set:` value over a step's result).
  The just-completed step's `set:`, a transition's target `args` and the arc
  `set:` are applied after that, so the guards right after them (the
  completed step's arcs, the target's `when:`) see them over everything.
  A guard naming what the server binds and the local runtime has no value
  for (`execution_id`, `catalog_id`, `version`, `path` without
  `metadata.path`; `event` outside a loop step's `next:`) is false locally,
  and is a `local_runtime` warning (`--strict` refuses it). The check is
  deliberately conservative: a guard using `execution_id`, `catalog_id`,
  `version` or `path` always warns, even when a workload key, a `set:`, a
  target's `args`, an arc `set:` or `--set` binds the name locally, with
  only two exemptions: `path` when the playbook's workload has a `path` key
  and there is no `metadata.path`; and, on a step's own `next:`, a name that
  step's `set:` writes with a constant value (no `{{ }}`) when the step
  cannot be skipped (no `when:`, or `when: null`) and no other key of that
  `set:` writes the same name (`execution_id` and `ctx.execution_id`). A
  `--target` entry gets no other exemption. Some of these warnings are for guards that would in
  fact behave the same on the server; refusing them under `--strict` is
  accepted by design. The whole `ctx` / `workload` is truthy in a bare guard
  (`{{ ctx }}`, `{{ not workload }}`), but a field read through it
  (`ctx.execution_id`, `ctx.steps`, `ctx.<step>.status`, `ctx.<set var>`,
  `workload.<x>` without a workload key `x`) is resolved by the server from
  its whole execution context, which the local runtime does not build: only
  `ctx.<workload key>` / `workload.<workload key>` match, and every other
  field read is always a `local_runtime` warning (`--strict` refuses it),
  also on the arcs of a step named `ctx` / `workload`.
- In a step that contains an async kind: playbook call, --strict warns on every execution_id read in that step (conservative: the local runtime does not track where the async result is copied).
- `when:` conditions understand `==`, `!=`, `in`, `not in`, `not`, `and`,
  `or`, parentheses and a truthy check. A relational operator (`<`, `>`,
  `<=`, `>=`) is not evaluated locally: the run stops with an error naming
  the condition, rather than taking the branch silently (`n > 5`, `n>5`,
  `{{ n>=5 }}` alike; a rendered value that is markup, such as `<b>x</b>`,
  is still read as text). Write the condition
  with `==` / `!=` / `in`, or run the playbook with `--runtime distributed`.
  A variable's value is always compared as data: a value holding quotes or
  `or` / `and` cannot change the condition. A value that contains both a
  single and a double quote stops the run with an error naming the variable.
- `kind: duckdb` opens the database named by `db_path:`, locally and on the
  worker. Without `db_path:` the two differ: locally the step persists to
  `.noetl/state.duckdb` next to the playbook, while the worker uses an
  in-memory database (nothing survives the step). The CLI-only spelling
  `db:` is not a worker field: locally it names the file, the worker ignores
  it and runs in memory. Each such tool is one `local_runtime` warning
  (`--strict` refuses it); set `db_path:` explicitly to get the same
  behaviour in both.
- Fan-out branches run one after another, not in parallel. Each branch gets
  its own copy of the context, as on the server, so target `args`, arc `set`
  and a branch's step `set` never reach a sibling.
- A join (a step with more than one forward upstream `next` arc, as in a
  diamond `start -> [left, right]`, `left -> right`) runs once, after all the
  fan-out's branches, like the server's reduce barrier. It sees every
  upstream's result and runs on the variables of the branch whose upstream
  finished last. A loop back-edge into a step does not make it a join and
  re-runs it, as on the server. `executor.spec.final_step` runs after the
  graph only if that step has not run already.
- A fan-in join inside a loop (two branches of one fan-out meet again in the
  same pass, with the fan-out and the join on one cycle) is refused before
  any step runs, by `noetl run` and `noetl dsl validate --runtime local`.
  The error names the join and the cycle. Every arc into such a join is a
  loop back-edge, so the server's reduce barrier does not gate it and its
  behaviour there depends on timing; locally it would run once per arrival.
  Move the join out of the loop, or make the fan-out exclusive.
- Deprecated `case:` routes are not joined: a step reached through `case:`
  `then:` / `else:` routes runs once per route that reaches it, and the
  fan-in and loop checks above do not look at `case:` routes. `case:` is
  rejected by the server, warns locally (`--strict` refuses it) and will be
  removed in 10.0.0; rewrite it with step `when:` plus a `next:` router to get
  join semantics.

When a step's `when:` is false, the step is skipped (no tool, no `set`) and
its own `next` is followed, taking the first matching transition only, as on
the server.

Step `args:` follows the worker. The worker copies the step `args` map into
the config of every tool that sets no `args` / `input` of its own, and each
tool reads that field in its own way. The one exception is `kind: container`:
there `args` is the command line (argv), so the worker never injects it. Step
`args` is not a template variable on the worker either (`{{ args.k }}` does
not resolve), and the same holds locally.

| Tool kind | What step `args:` does (worker and local) |
|---|---|
| `playbook` | becomes the child's input (its workload) |
| `mcp` | becomes the call's `arguments` |
| `rhai` | becomes the script's `args` (values as strings) |
| `agent` | becomes `input`: the remote agent's input for `framework: remote`; a non-empty one on another framework is the agent tool's configuration error |
| `shell`, `http`, `duckdb`, `postgres`, `provider`, `auth`, `sink`, `object_store` | passed to the tool, which has no `args` field, so nothing reads it (`warning[dialect]`) |
| a tool pipeline | passed to `task_sequence`, which reads each task's own `input:`, not this field (`warning[dialect]`) |
| `container` | never injected (`args` is argv); `warning[dialect]` (the local runtime does not run containers) |
| any tool with its own `args` / `input` | the tool's own value wins; `warning[dialect]` |

Step-level `input:` (CLI-only) is a deprecated alias of step `args:` and is
removed in 10.0.0. Until then it is handed to the tool like step `args` (when
the step has no `args`), it still binds `input.<key>` template variables, and
each use prints a `warning[dialect]`.

### Object storage: `kind: object_store`

CLI-only, not deprecated. It reads and writes Google Cloud Storage
(`provider: gcs`) and S3 or an S3-compatible store (`provider: s3`), with the
operations `bucket_create`, `bucket_list`, `bucket_delete`, `object_put`,
`object_get`, `object_head`, `object_list` and `object_delete`:

```yaml
keychain:
  - { name: tenant_a, credential: tenant_a_s3 }
workflow:
  - step: start
    tool:
      kind: object_store
      provider: s3
      endpoint: https://minio.example.com
      region: us-east-1
      operation: object_put
      bucket: reports
      key: "{{ workload.day }}/report.json"
      content: "{{ workload.report }}"     # or file_path: ./report.json
      auth: tenant_a
```

- **Credentials.** `auth:` is an alias (`tenant_a` or `{credential:
  tenant_a}`; the local credential store first, then the root `keychain:`), or
  a map of literal or templated values. Without `auth` the tool uses ambient
  credentials (Google ADC, `AWS_*`). A blank or null `auth` is an error, and
  so is an alias that does not resolve: neither falls back to ambient ones.
- **Emulators.** With `STORAGE_EMULATOR_HOST` set, a GCS step without its own
  `endpoint` is anonymous and its alias is not looked up. A plain `http://`
  GCS endpoint is anonymous too, and an error with credentials.
- **Text is not converted.** A key `"007"` or `"true"` and a trailing newline
  are sent as written. Only `auth` or `content` given as one lone
  `{{ expression }}` that holds a map or a list becomes that map or list.
- **Local files.** `file_path` and `auth.service_account_file` (inline or in
  the credential an alias names) are relative to the playbook. See [bundle capabilities](docs/bundle-capabilities.md#object-storage)
  for the limits in a bundle.
- **Checks at load.** An unknown key, or one the provider or operation does
  not use, is an error before the first step runs, with or without
  `--strict`. Templated values are checked when the step runs.

### `noetl serve` as a container service

`noetl serve` (MCP tools and agents from playbooks that opt in with
`metadata.expose`) has flags for running in a container on Cloud Run or
Kubernetes:

| Flag | What it does |
|---|---|
| `--port N` | Listen on `0.0.0.0:N`. Without `--listen` and `--port`, a non-empty `PORT` environment variable (Cloud Run sets it) does the same, and the startup line says so. `--listen` wins and then `PORT` is ignored. A non-loopback listener still needs `--token-file` |
| `--strict` | Refuse to start when a playbook declares `expose` but cannot be served (instead of listing it as not served) |
| `--no-rescan` | Scan the playbook directory once at startup instead of on every request (playbook files are still read when a run starts) |
| `--shutdown-grace S` | On SIGTERM or Ctrl-C, drain in-flight work for at most `S` seconds (default 8, under Cloud Run's 10) |

`GET /healthz` is liveness; `GET /readyz` answers `200 {"status":"ready"}`, or
`503` while draining, when the playbook directory is missing, or (with
`--strict`) when a playbook cannot be served. Neither needs the bearer token.

```bash
noetl serve --playbooks /app/playbooks --token-file /secrets/serve-token --strict --no-rescan
```

### Webhooks with `noetl serve --webhooks`

A playbook that declares `metadata.expose.webhook` becomes `POST
/hooks/<path>` when `noetl serve` runs with `--webhooks` (off by default). By
default the run is synchronous: the response is the playbook's result
(`result_step`, else its final result); `mode: async` answers `202` with a
task to poll instead. Examples: `examples/webhook/`.

```yaml
metadata:
  path: examples/webhook/order_status
  expose:
    webhook:
      path: orders/status            # POST /hooks/orders/status (default: metadata.path)
      auth:
        kind: bearer
        credential: order_status_hook  # NOETL_CREDENTIAL_ORDER_STATUS_HOOK, the credentials file, or gsm:// in either
      result_step: respond
      timeout: 20                    # seconds, 1..=120 (default 30)
      max_body_bytes: 16384          # default 256 KiB, at most 1 MiB
      input_schema:                  # required; enforced at every depth
        type: object
        required: [order]
        properties:
          order:
            type: object
            required: [id, qty]
            properties:
              id: { type: string, pattern: "^[A-Z]{2}-[0-9]{1,10}$" }
              qty: { type: integer, minimum: 1 }
```

- **Auth is per route**: `Authorization: Bearer <secret>` (`kind: bearer`)
  or an HMAC-SHA256 signature of the raw body (`kind: hmac`, below). The
  secret is the value of a credential alias (environment, credentials file,
  or a `gsm://` Secret Manager reference held in either), compared in
  constant time, and re-resolved in the background every 60 s, so a rotated
  secret is picked up within 2 minutes (plus `NOETL_GSM_CACHE_TTL_SECS` for
  `gsm://`) without a restart. `--token-file` does not apply to `/hooks/*`.
  `auth: {kind: none, allow_unauthenticated: true}` is for local testing:
  it also needs `--allow-unauthenticated-webhooks` and a loopback listener.
- **HMAC signatures** (`kind: hmac`), checked on the raw bytes before the
  body is parsed:

  ```yaml
      auth:
        kind: hmac
        credential: order_events_hook          # the signing secret
        previous_credential: order_events_old  # optional; accepted too while rotating
        signature_header: x-signature          # default; `sha256=<hex>`, `<hex>`, or `t=<unix>,v1=<hex>`
        timestamp_header: x-timestamp          # optional when the signature carries `t=`
        tolerance_secs: 300                    # replay window (default 300, at most 3600)
  ```

  With a timestamp the signed bytes are `<timestamp>.<raw body>` and a
  timestamp outside `tolerance_secs` is refused. A sender that cannot sign a
  timestamp needs `require_timestamp: false` (raw-body signature, no replay
  window). Every failure is the same `401`. The window bounds replays but
  does not stop them (a captured request is accepted again while its
  timestamp is fresh; there is no nonce store), so make the playbook
  idempotent where a repeat matters. To rotate, put the new secret in
  `credential` and the old one in `previous_credential` (resolved at startup,
  tried only when the current secret does not match, and re-resolved in the
  background when used after a minute), switch the
  sender, then remove `previous_credential`. Sign a test request:

  ```bash
  body='{"event": "order.paid", "order_id": "AB-12"}'; ts=$(date +%s)
  sig=$(printf '%s.%s' "$ts" "$body" | openssl dgst -sha256 -hmac "$SECRET" -r | cut -d' ' -f1)
  curl -s localhost:8765/hooks/orders/events -H 'content-type: application/json' \
    -H "x-signature: sha256=$sig" -H "x-timestamp: $ts" -d "$body"
  ```
- **The body** must be a JSON object (`Content-Type: application/json`) no
  larger than `max_body_bytes`. It is validated against `input_schema`
  (`type`, `properties`, `required`, `additionalProperties`, `items`, `enum`,
  `const`, length, pattern, number and item bounds; other keywords are refused
  when the playbook loads). Unknown keys are refused at the top level, and in
  every object schema that lists `properties`, unless `additionalProperties`
  allows them. The top-level keys become **typed** workload values
  (`workload.order.qty` is a number), every string and key is defanged
  (`{{` → `{ {`), and nothing from the body is ever template-rendered.
- **Statuses**: `200` result, `401` auth (one generic answer), `404` unknown
  route, `405` not POST, `413` too large, `415` not JSON, `400` invalid JSON,
  `422` schema (the locations and rules that failed, never the values),
  `503` no free slot, shutting down, the route catalog still loading at startup, or a credential that does not resolve,
  `504` timeout, `500 {"error": "playbook_failed", "request_id"}` (the scrubbed
  detail only with `expose_errors: true`; the log has it under the same id).
- **Async routes** (`mode: async`) answer `202 {"task_id", "status":
  "submitted", "status_url": "/hooks/tasks/<id>"}` and run in the background
  (holding a run slot). `GET /hooks/tasks/<id>` returns `{task_id, route,
  status, result? | error?, timed_out?, expires_at?}`; it is guarded by the
  global `--token-file` bearer (without one, it answers on a loopback listener
  only). `timeout` is for sync routes.
- **What is stored** follows `persist` (default `none`), in memory or in
  `--task-db`:
  - `none`: a task's status only (no body, no result; a failure is
    `playbook_failed`). A sync route with `persist: none` stores nothing.
  - `result`: also the scrubbed result (and the scrubbed error with
    `expose_errors: true`).
  - `input_and_result` (`mode: async` only): also the validated body, so a
    restart reruns a task that was running (at least once, up to 3 starts, if
    the body still passes the route's `input_schema`). Otherwise a task a
    restart interrupted is failed by name.

  A sync route with `persist` other than `none` records its run too: a `504`
  then carries `task_id` and `status_url`, and the task says `"timed_out":
  true`. A finished task is deleted `retention_secs` after it finished
  (default 86400, 60..=2592000; `expires_at` is in unix seconds), or earlier
  when the store's row cap (1024 in memory, 10 000 in `--task-db`, shared
  with agent tasks) pushes the oldest finished rows out. Request
  bodies are never logged. An older `--task-db` file is migrated in place
  (`PRAGMA user_version` 3); do not open a migrated file with a 9.10 or older
  binary.
- **Idempotency keys**: `idempotency: {header: x-event-id, ttl_secs: 86400,
  on_conflict: replay}` runs the first delivery of a key; a repeat within
  `ttl_secs` gets the first answer again (`Idempotent-Replayed: true`; the
  same `202` for async routes; for sync routes the result only when
  `persist` keeps results), `409 in_progress` (`Retry-After: 1`) while the
  first still runs, `409 duplicate` with `on_conflict: reject`, and `422` when
  the body differs. A failed sync run releases its key; the run settles its
  key itself, also after a `504` or a sender hang-up. `ttl_secs` must be at
  least a sync route's `timeout` (a run that outlives its `504` past
  `ttl_secs` can be started again by a retry). On routes that record tasks
  a finished key is kept for `min(ttl_secs, retention_secs)`. A malformed key
  gets `400`; a repeat is answered without a run slot. Keep `ttl_secs` well
  above `timeout`. Of the key and body only digests are stored, plus the
  scrubbed answer when `persist` keeps results; in memory, or in
  `--task-db` across restarts, and per instance: keep playbooks idempotent
  too.
- **Rate and concurrency limits**: `rate_limit: {per_caller_per_minute: 60,
  per_caller_burst: 10, per_minute: 600, burst: 50, max_concurrent: 2}`
  (at least one of the rates or `max_concurrent`; a burst defaults to its
  per-minute rate, at most 100 000). Over a
  bucket: `429 {"error": "rate_limited"}` with `Retry-After`; over the
  route's `max_concurrent`: `429 {"error": "route_busy"}` (all of
  `--max-concurrent` busy stays `503`). The per-caller bucket is checked
  before auth and before the body is read, the route bucket after auth.
  The caller is the TCP peer, or behind proxies `--trust-proxy N` (Cloud
  Run: 1) the `N`th `X-Forwarded-For` entry from the right; IPv6 per `/64`.
  Buckets are in memory, per instance. A body must arrive within 10 s
  (`408`; about 100 KB/s for a 1 MiB body).
- **Google OIDC tokens** (`kind: google_oidc`): for callers that send a
  Google-signed ID token, such as Pub/Sub push subscriptions, Cloud
  Scheduler and Cloud Tasks:

  ```yaml
      auth:
        kind: google_oidc
        service_accounts: [orders-push@PROJECT.iam.gserviceaccount.com]  # the token's verified email
        audience: https://orders-abc123-uc.a.run.app/hooks/orders/events # default: --public-url + /hooks/<route>
  ```

  The RS256 signature is checked against Google's JWKS (cached for its
  `max-age`, refetched on an unknown `kid` at most every 30 s), then `iss`
  (`accounts.google.com`, with or without `https://`), `exp` / `iat` (60 s
  skew), `aud`, `email_verified` and `email`. The audience is never taken
  from the request: without `audience` the route needs `--public-url` (else
  it is refused). Every failure is the same `401`; no usable key set `503`.
- **Pub/Sub push** (`format: pubsub_push`): the body is a Pub/Sub push
  envelope (or, with `pubsub: {wrapper: none}`, the raw message data with
  the metadata in `x-goog-pubsub-*` headers). The playbook gets typed,
  defanged `workload.message.data` (JSON when it parses, else text),
  `.attributes`, `.message_id`, `.publish_time`, `.ordering_key`,
  `.delivery_attempt` and `workload.subscription`; `input_schema` checks the
  data. A run that finished answers `204` (an ack); a failed run `500`, a
  timeout `504`, busy `503` / `429` (nacks: Pub/Sub redelivers); a malformed
  envelope `400`. The idempotency key defaults to the message id, so a
  redelivery of a message that already ran is acked without a second run.
  Routes must be `mode: sync`. Guide: `docs/pubsub-push-cloud-run.md`.
- **In a container**: `noetl serve --webhooks --no-mcp --no-agents --strict
  --no-rescan --playbooks /app/playbooks` with `PORT` set listens on
  `0.0.0.0:$PORT` and needs no `--token-file` (only the webhook routes are
  served; without one, `GET /hooks/tasks/<id>` answers `403` there). `--strict` refuses to start when a playbook cannot be served or a
  route credential does not resolve; `/readyz` reports readiness.
- **With a subscription**: `noetl subscribe orders.yaml --serve
  127.0.0.1:8765 --serve-webhooks --serve-task-db ./tasks.db` runs the
  subscription and serves the playbooks (`--serve-playbooks`, default
  `--playbook-dir`, then the spec's directory) in one daemon. These
  `noetl serve` options are there with a `serve-` prefix and apply to the
  served side only: `--serve-webhooks`, `--serve-strict`, `--serve-task-db`,
  `--serve-max-concurrent` (subscription dispatches are not counted),
  `--serve-trust-proxy`, `--serve-no-mcp`, `--serve-no-agents`,
  `--serve-token-file` (and `--callback-origin`). Not available there:
  `--allow-unauthenticated-webhooks`, `--no-rescan`, `--shutdown-grace`
  (8 s) and `--check`. The subscription starts once the server is bound
  and its startup checks passed, so a server that cannot start
  (`--serve-strict`, bind) fails the command before any message is taken.
  One shutdown signal stops both; a server that stops later with an error
  stops the subscription too and the command exits non-zero. With `--once`
  or `--max-messages` the server lives as long as the subscription.

### Running the NoETL Server and Worker

The NoETL server and worker are the Rust binaries **`noetl-control-plane`**
(from [noetl/server](https://github.com/noetl/server)) and **`noetl-worker`**
(from [noetl/worker](https://github.com/noetl/worker)). The `noetl` CLI does not
start them: `noetl server start` and `noetl worker start` were removed together
with the old Python server/worker. They now exit with an error that explains
what to run instead.

Ways to get them running:

- **Run the binaries directly.** CLI release archives and the `.deb` include
  `noetl-control-plane` and `noetl-worker` next to `noetl`/`ntl` when noetl/server
  and noetl/worker publish a prebuilt binary for that platform (see
  [CLI Tarball Contract](#cli-tarball-contract); their releases don't attach
  binaries yet). You can also build them with noetl/ops:
  ```bash
  # from a noetl/ops checkout
  scripts/local-build/noetl-local-build.sh --repos server,worker
  ```
- **Deploy to a local kind cluster** with the noetl/ops playbook
  `automation/development/noetl.yaml` (kind only; it refuses GKE and other
  managed-Kubernetes contexts).
- **Deploy to GKE** with the noetl/ops Rust-stack manifests in
  `ci/manifests/noetl/` (the `*-prod.yaml` files), described in
  `automation/gcp_gke/README.md`.

Both binaries need `NOETL_COMMAND_BUS`, `NOETL_EVENT_BUS` and the EHDB addresses
in their environment. There are no defaults; see the noetl/ops deployment for a
working configuration. To initialize the database schema (what the old
`noetl server start --init-db` did), run `noetl db init` against the running
server. It calls `POST /api/db/init`.

#### Cleaning up after the legacy Python server/worker

`noetl server stop` and `noetl worker stop` stay available to stop processes that
an older CLI started from PID files in `~/.noetl`. They only signal a process
that is exactly the requested component: for `server stop`, its executable (or
argv[0]) is `noetl-control-plane` or `noetl-server`, or it runs
`python -m noetl.server`; for `worker stop`, `noetl-worker` or
`python -m noetl.worker`. A worker never satisfies `server stop`, and the name
appearing elsewhere in the command line (such as a log file path) does not count.
If the PID now belongs to something else, they refuse to signal it and delete the
stale PID file. The identity is checked again right before SIGTERM and SIGKILL.
These commands do not read `~/.noetl/config.yaml`.

```bash
noetl server stop
noetl server stop --force  # Force stop without confirmation
noetl worker stop          # Interactive selection if multiple PID files
noetl worker stop --name my-worker --force
```

When no `--name` is given, `noetl worker stop` uses `WORKER_POOL_NAME` (or the
legacy `NOETL_WORKER_POOL_NAME`) to pick the PID file if one matches.

### Database Management

Initialize database schema:
```bash
noetl db init
```

Validate database schema:
```bash
noetl db validate
```

### Build Management

Build NoETL Docker image:
```bash
noetl build
noetl build --no-cache  # Build without using cache
```

The build command:
- Builds the Docker image with a timestamp-based tag
- Saves the tag to `.noetl_last_build_tag.txt` for deployment use
- Streams build output to console

### Kubernetes Deployment

The CLI no longer deploys NoETL to Kubernetes. The old `noetl k8s` commands are
deprecated and hidden from `--help`. They built a CLI-only image and expected
manifests that are not in this repository. Use noetl/ops instead:

- kind: `automation/development/noetl.yaml`
- GKE: `ci/manifests/noetl/*-prod.yaml` (see `automation/gcp_gke/README.md`)

### Configuration and Contexts

`noetl` supports multiple contexts to manage different server environments.

#### Add a Context
```bash
noetl context add local --server-url http://localhost:8082 --set-current
noetl context add prod --server-url http://noetl-server:8082
```

#### List Contexts
```bash
noetl context list
```

#### Switch Context
```bash
noetl context use prod
```

#### Show Current Context
```bash
noetl context current
```

### Gateway Mode (No Port-Forward)

Use Gateway as API entrypoint (with auth) instead of port-forwarding to `svc/noetl`.

Token flow:
- Auth0 issues `id_token` / `access_token` after user login.
- `noetl auth login` sends that token to **Gateway** (`/api/auth/login`).
- Gateway validates via auth playbooks and returns `session_token` for protected `/noetl/*` calls.

1. Add/use a gateway context:
```bash
noetl context add gateway \
  --server-url https://gateway.mestumre.dev \
  --auth0-domain mestumre-development.us.auth0.com \
  --auth0-client-id '<AUTH0_CLIENT_ID>' \
  --auth0-redirect-uri 'https://mestumre.dev/login' \
  --set-current
```

2. Login and cache session token in current context:
```bash
noetl auth login --auth0-token '<ID_TOKEN_FROM_AUTH0>'
# or:
noetl auth login --auth0-callback-url 'https://mestumre.dev/login#id_token=...'
# or (email/login hint -> CLI prompts for callback URL/token once):
noetl auth login --auth0 'akuksin@gmail.com'
# or (gcloud-style browser/device flow, no callback copy/paste):
noetl auth login --browser
# or (gcloud-style browser + localhost callback PKCE flow):
noetl auth login --browser-pkce
# with login hint and explicit callback port:
noetl auth login --browser-pkce --auth0 user@example.com --pkce-port 8765
```

3. Run commands through gateway proxy:
```bash
noetl --gateway register playbook -f tests/fixtures/playbooks/api_integration/amadeus_ai_api/amadeus_ai_api.yaml
noetl --gateway register credential -f tests/fixtures/credentials/pg_k8s.json
noetl --gateway exec catalog://tests/fixtures/playbooks/batch_execution/traveler_batch_enrichment_in_step@4 -r distributed
```

You can also pass token inline:
```bash
noetl --gateway --session-token '<gateway-session-token>' catalog list Playbook
```

Clear cached token:
```bash
noetl auth logout
```

Password grant without storing secrets locally:
```bash
# one-time secret (not persisted in context)
noetl auth login --auth0 'user@example.com' --password --auth0-client-secret "$AUTH0_CLIENT_SECRET"

# or ephemeral env var
NOETL_AUTH0_CLIENT_SECRET="$AUTH0_CLIENT_SECRET" noetl auth login --auth0 'user@example.com' --password
```

PKCE callback notes:
- `--browser-pkce` starts a temporary local callback listener (default: `http://127.0.0.1:8765/callback`).
- Override callback URI with `--auth0-redirect-uri` (must be `localhost`/`127.0.0.1`).
- If your Auth0 application is confidential, you may still pass `--auth0-client-secret` for token exchange.

### Console Mode (REPL)

Run CLI commands without leaving a persistent prompt:

```bash
noetl console
```

Prompt format:
- `noetl(<context>@<server>|api)>` for direct API calls
- `noetl(<context>@<server>|gw)>` for gateway proxy mode

Examples inside console:
```bash
context current
context use gke-prod
where
--gateway catalog register tests/fixtures/playbooks/quantum_cudaq/quantum_cudaq.yaml
exec tests/quantum/cudaq_ai_pipeline -r distributed
status 123456789012345678 --json
```

Exit console:
```bash
exit
```

#### End-to-End: Switch Context and Register via Gateway

This is the recommended operator flow for switching between local, direct cluster, and gateway access.

1. Create base contexts once:
```bash
# Local development (file-path playbooks, no server required)
noetl context add local-dev \
  --server-url http://localhost:8082 \
  --runtime local \
  --set-current

# Direct NoETL API (kind/GKE API endpoint via port-forward or internal URL)
noetl context add kind-cluster \
  --server-url http://localhost:8082 \
  --runtime distributed

# Gateway entrypoint (public URL, authenticated /noetl/* proxy)
noetl context add gateway-prod \
  --server-url https://gateway.mestumre.dev \
  --runtime distributed \
  --auth0-domain mestumre-development.us.auth0.com
```

2. Switch to gateway context and authenticate:
```bash
noetl context use gateway-prod
noetl auth login --auth0-callback-url 'https://mestumre.dev/login#id_token=...'
```

3. Register credentials and playbooks through gateway proxy:
```bash
noetl --gateway catalog register tests/fixtures/credentials/pg_k8s.json
noetl --gateway catalog register tests/fixtures/playbooks/api_integration/amadeus_ai_api/amadeus_ai_api.yaml
```

4. Verify registration through the same gateway context:
```bash
noetl --gateway catalog list Credential --json
noetl --gateway catalog list Playbook --json
```

5. Switch back when done:
```bash
noetl context use local-dev
```

References:
- https://noetl.dev/docs/reference/noetl_cli_usage
- https://noetl.dev/docs/cli/
- https://noetl.dev/docs/gateway/

### CLI Mode

#### Catalog Management

Register a resource (auto-detects kind: Credential or Playbook):
```bash
noetl catalog register tests/fixtures/playbooks/data_transfer/http_to_postgres_transfer/http_to_postgres_transfer.yaml
```

Get resource details:
```bash
noetl catalog get tests/fixtures/playbooks/data_transfer/http_iterator_save_postgres
```

List resources:
```bash
noetl catalog list Playbook --json
```

#### Execution

Execute a playbook:
```bash
noetl execute playbook tests/fixtures/playbooks/regression_test/master_regression_test --json
```

Rerun an existing execution:
```bash
noetl execute rerun 522107710393811426 --json
```

Get execution status:
```bash
noetl status 522107710393811426 --json
```

#### Credentials

Get credential details:
```bash
noetl get credential gcs_service_account --include-data
```

#### SQL Query Execution

Execute SQL queries via NoETL Postgres API:

```bash
# Query with table format (default)
noetl query "SELECT * FROM noetl.keychain LIMIT 5"

# Query with specific schema
noetl query "SELECT execution_id, credential_name FROM noetl.keychain WHERE execution_id = 12345" --schema noetl

# Query with JSON output
noetl query "SELECT * FROM noetl.event ORDER BY created_at DESC LIMIT 10" --format json

# Query public schema tables
noetl query "SELECT * FROM users LIMIT 5" --schema public --format table
```

**Output Formats:**
- `table` (default): Formatted ASCII table with borders
- `json`: Pretty-printed JSON output

**Example Output (table format):**
```
┌────────────────────┬────────────────┬──────────────┐
│ execution_id       │ credential_name│ access_count │
├────────────────────┼────────────────┼──────────────┤
│ 507861119290048685 │ openai-api-key │ 0            │
│ 507861119290048686 │ postgres-creds │ 2            │
└────────────────────┴────────────────┴──────────────┘
(2 rows)
```

#### Registering (Legacy/Explicit)

Register a Credential:
```bash
noetl register credential -f tests/fixtures/credentials/pg_k8s.json
```

Register a Playbook:
```bash
noetl register playbook -f tests/fixtures/playbooks/api_integration/auth0/provision_auth_schema.yaml
```

#### Direct Execution/Status/List

Execute a Playbook:
```bash
noetl execute playbook api_integration/auth0/provision_auth_schema
```

Rerun a Playbook Execution:
```bash
noetl execute rerun <execution_id>
```

Get Execution Status:
```bash
noetl status <execution_id>
```

List Resources:
```bash
noetl list Playbook
```

### Local Feather event buffer and `noetl push` (R-1.4)

Blueprint § H.11. Each local execution gets a directory under `$NOETL_LOCAL_DIR`
(default `~/.noetl/local`):

```
~/.noetl/local/<execution_id>/
  events.feather   Feather V2 (Arrow IPC file): event_id, execution_id, event_type, step,
                   status, created_at, context, result, meta, parent_event_id, payload_ref
  metadata.json    execution_id, started_at, playbook_path, status, stack, labels, pushed_at
```

Every flush writes the complete file to a temp path and renames it into place, so the
file on disk is always a valid Feather file, even after a crash. pyarrow reads it with
`pyarrow.feather.read_table`.

```bash
noetl run ./foo.yaml -r local --event-buffer          # record the run's events
EID=$(noetl buffer init --stack my-stack)             # or write from shell steps
noetl buffer append $EID --event-type provider.fact --result-json '{"data":{"provider_fact":{…}}}'
noetl buffer close $EID --status COMPLETED
noetl buffer cat --stack my-stack --event-type provider.fact   # decode to JSON lines
noetl provider drift --playbook infra.yaml --facts-file ~/.noetl/local/$EID/events.feather
noetl push --all --stack my-stack --server http://localhost:8082
```

`noetl push` POSTs each closed execution's `events.feather` to `/api/events/batch` as
`application/vnd.apache.arrow.file`, with `X-NoETL-Execution-Id` and `X-NoETL-Event-Count`
headers. It pushes the oldest execution first, stops at the first failure, and records
`pushed_at` so an execution is sent only once. The server appends the events to the EHDB
event log (`NOETL_EVENTS_ARROW_INGEST=enabled` on the server; it is off by default) and
`noetl provider --server` reads them back from there.

### Interactive TUI Mode

Run `noetl` with the `-i` or `--interactive` flag:

```bash
noetl --interactive
```

- **Navigation**: Use Up/Down arrows or `j`/`k` to navigate lists.
- **Refresh**: Press `r` to refresh the data.
- **Quit**: Press `q` to exit.

## Docker Integration

The `noetl` binary is built into the Docker image using a multi-stage build:

```dockerfile
# Rust builder stage compiles the CLI
FROM rust:1.75-slim as rust-builder
WORKDIR /build
COPY cli/ ./
RUN cargo build --release

# Production stage includes the binary
COPY --from=rust-builder /build/target/release/noetl /usr/local/bin/noetl
```

The `noetl` CLI is not the server or worker entrypoint in Kubernetes. The server
and worker deployments run the Rust binaries `noetl-control-plane` and
`noetl-worker` directly. Their manifests and environment (`NOETL_COMMAND_BUS`,
`NOETL_EVENT_BUS`, EHDB addresses) live in noetl/ops. On GKE they are the
Rust-stack manifests `ci/manifests/noetl/*-prod.yaml`. On kind
(`ci/manifests/kind/noetl`), deploy with `automation/development/noetl.yaml`. That
playbook builds the server and worker images natively on the host, loads them
into the cluster as `localhost/...` images and points the deployments at those
tags; it does not pull them from a registry.

## Command Reference

Common operations with the `noetl` CLI:

| Operation | Command |
|-----------|---------|
| Build Docker image | `noetl build` |
| Deploy to kind | noetl/ops `automation/development/noetl.yaml` |
| Deploy to GKE | noetl/ops `ci/manifests/noetl/*-prod.yaml` (see `automation/gcp_gke/README.md`) |
| Start server | `noetl-control-plane` (or deploy with noetl/ops, as above) |
| Start worker | `noetl-worker` (or deploy with noetl/ops, as above) |
| Initialize DB schema | `noetl db init` (against a running server) |
| Execution status | `noetl status <execution_id>` |

## Release and Distribution Channels

This repository (`cli`) is the release coordinator for all public distribution channels.

### Channel Matrix

| Component | Repo | Crates.io | GitHub Release Tarballs | Homebrew | APT | Container Image |
|-----------|------|-----------|--------------------------|----------|-----|-----------------|
| CLI (`noetl`, `ntl`) | `noetl/cli` | ✅ `noetl` | ✅ | ✅ `noetl/homebrew-tap` | ✅ `noetl/apt` | Optional |
| Server (`noetl-server`) | `noetl/server` | ✅ `noetl-server` | Optional | Optional | Optional | ✅ GHCR/GCR |
| Worker (`noetl-worker`) | `noetl/worker` | ✅ `noetl-worker` | Optional | Optional | Optional | ✅ GHCR/GCR |
| Gateway (`noetl-gateway`) | `noetl/gateway` | ✅ `noetl-gateway` | Optional | Optional | Optional | ✅ GHCR/GCR |
| Shared tools (`noetl-tools`) | `noetl/tools` | ✅ `noetl-tools` | n/a | n/a | n/a | n/a |

### Cloud Build vs Release Tarballs

- **Use GitHub Actions + GitHub Releases** to produce and publish CLI tarballs.
- **Use Cloud Build** for Kubernetes/deployment container images (GKE), not for Homebrew/APT artifact generation.

### Required Tokens/Secrets

For fully automated release, configure:

- `CRATES_IO_TOKEN` (all crates: `cli`, `tools`, `server`, `worker`, `gateway`)
- `HOMEBREW_TAP_PUSH_TOKEN` (push to `noetl/homebrew-tap`)
- `APT_REPO_PUSH_TOKEN` (push to `noetl/apt`)
- `GH_RELEASE_TOKEN` (if release upload does not use `GITHUB_TOKEN`)
- `GHCR_TOKEN` / cloud registry credentials (for server/worker/gateway images)
- `APT_GPG_PRIVATE_KEY`, `APT_GPG_PASSPHRASE` (if signing APT metadata)

### Standard Release Order (vX.Y.Z)

1. Publish library dependency first:
   - `noetl-tools`
2. Publish executables:
   - `noetl-worker`
   - `noetl-server`
   - `noetl-gateway`
   - `noetl` (CLI)
3. Build and upload CLI release tarballs (must contain **both** `noetl` and `ntl` binaries).
4. Update and push Homebrew formula in `noetl/homebrew-tap`.
5. Append `.deb` packages to `noetl/apt` (do not delete old versions), regenerate metadata, sign, push.
6. Build/push server, worker, gateway container images (Cloud Build or GH Actions), then deploy.

### CLI Tarball Contract

Each CLI release must ship archives containing both binaries:

- `noetl`
- `ntl`

When noetl/server and noetl/worker publish a prebuilt binary for the same target,
the release also bundles `noetl-control-plane` and `noetl-worker` in the archive
and in the `.deb` (`/usr/bin`). They are downloaded from those repos' GitHub
releases by `ci/fetch-companion-binaries.sh` and are not compiled in this
workflow. The workflow defaults to their latest releases; to pin, set the repo
variables `NOETL_SERVER_RELEASE` / `NOETL_WORKER_RELEASE` (e.g. `2.3.4`). If no
binary is published for a target, the job logs a warning and ships the archive
without it. Every packaging step ends with a summary line, also written to the
job summary, such as
`Companion binaries (linux-x86_64): bundled=[none] missing=[noetl-control-plane,noetl-worker]`.

**Dependency:** this only bundles anything once noetl/server and noetl/worker
attach per-target binaries (for example
`noetl-control-plane-x86_64-unknown-linux-gnu.tar.gz`) to their GitHub releases.
Until they do, archives and the `.deb` contain only `noetl` and `ntl`, and the
summary line reports both companions as missing. The Apple Silicon archives
built on the Mac Studio by noetl/ops `scripts/local-build/noetl-publish-mac.sh`
don't use this script and contain only `noetl` and `ntl` for now.

Verification examples:

```bash
cargo build --release --bins
ls -l target/release/noetl target/release/ntl

cargo package --list
cargo publish --dry-run
```

### Homebrew Update Contract

Homebrew tap repo: `https://github.com/noetl/homebrew-tap`

- Formula path: `Formula/noetl.rb`
- Use GitHub release source tarball URL (`https://github.com/noetl/cli/archive/refs/tags/vX.Y.Z.tar.gz`)
- Update SHA256 and version, commit, push.

### APT Update Contract

APT repo: `https://github.com/noetl/apt`

- Keep previously published `.deb` files in `pool/` (append-only).
- Regenerate `Packages`, `Packages.gz`, `Release`, `InRelease`.
- Sign repository metadata with release key.
- Commit and push updated repo metadata.

### Component Release Ownership

- `cli` repo owns release orchestration and docs.
- `server`, `worker`, and `gateway` repos each own:
  - crate publish config (`Cargo.toml`),
  - container image release path,
  - per-repo release workflow.
