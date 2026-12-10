# Plugins: compiled playbooks found by name

A plugin is a compiled bundle (`noetl compile`, a `.noetl` file) that other
playbooks call by name and version range instead of by path.

## Build and install

```bash
noetl compile orders/ --entry sync.yaml --name orders --bundle-version 1.2.0 -o orders-1.2.0.noetl
noetl plugin install orders-1.2.0.noetl          # or an https:// URL, or gs://bucket/obj
noetl plugin list
noetl plugin remove orders@1.2.0                 # or `orders` for every version
```

`install` verifies the bundle, then files it as
`~/.noetl/plugins/<name>/<version>/<name>-<version>.noetl` (set
`NOETL_PLUGIN_HOME` to use another directory). The version must be semver.
Reinstalling identical bytes is a no-op. Different contents under an
installed version are refused unless you pass `--force`: bump the version
instead. Plain `http://` is refused. `gs://` objects are read with
`gcloud storage cat`, using your own gcloud credentials.

## Call one

```yaml
- step: sync
  tool:
    kind: playbook
    path: plugin://orders@^1          # the bundle's entry
    # path: plugin://orders@^1#refund # a member path or metadata.name
    input: { since: "{{ workload.since }}" }
    return_result: true
```

An agent tool's `playbook:` binding and a subscription's `dispatch.playbook`
(local dispatch only; `--dispatch server` sends the reference to the server
as is) take the same form. From the command line, use
`noetl run plugin://orders@^1#refund` (local runtime).

The range is a Cargo-style semver requirement:
- `^1`, `~1.2`, or `>=1.4, <2`;
- a bare `1.2.3`, which means `^1.2.3`;
- no `@`, which means any release. A pre-release (`1.0.0-rc.1`) matches
  only a range that names a pre-release, as in Cargo.

The highest matching version wins. Its playbooks, including its own
children, run from the bundle in memory.

## Where noetl looks

1. `--plugins-dir DIR` (`noetl run`, `noetl serve`, `noetl subscribe`).
2. `NOETL_PLUGIN_PATH`, a list of directories (`:`-separated; `;` on Windows).
3. The plugin home, `~/.noetl/plugins`.

A directory can hold `*.noetl` files directly, identified by their manifest,
or use the installed `<name>/<version>/` layout. When two directories hold
the same version, the earlier one wins. On `noetl serve`, the `*.noetl` files
directly in `--plugins-dir` are also *served*: their exposed playbooks become
routes. Only the highest version of each bundle name is served (with `--bundle`
files too; a release ranks above a pre-release, and for the same version
the first file loaded wins), and a served
bundle decides the version a matching `plugin://` reference uses, so routes
and plugin calls run the same code. The installed layout is never served.

The first resolution of a plugin is pinned for the life of the process, and
a later reference to the same plugin reuses a pinned version when it
satisfies the range. A long-running `noetl serve` therefore does not switch
versions under running work: installing a newer version takes a restart.

Relative data paths in a plugin (a file sink, a DuckDB file) resolve next to
its bundle file. For an installed plugin that is
`~/.noetl/plugins/<name>/<version>/`. For a flat `*.noetl` in `--plugins-dir`
or `NOETL_PLUGIN_PATH` it is that shared directory, so two flat plugins that
write the same relative file overwrite each other, and a read-only image
directory (such as `/app` on Cloud Run) fails the write. Each version has
its own data. `noetl plugin remove` refuses to delete a version folder that
holds anything besides the bundle unless you pass `--force`. Use absolute
paths for data that has to outlive a version.

Plugins are resolved by the local runtime (`noetl run -r local`, `serve`,
`subscribe`). A playbook with a `plugin://` child submitted to the
distributed runtime fails on the worker.

`noetl compile` does not carry plugins into a bundle, and its manifest does
not list them yet. A `plugin://` child is resolved on the machine where the
bundle runs, so install it there too. A plugin file replaced after it was
loaded is refused if it no longer matches; restart to use the new file.
Signed bundles and capability checks are separate steps (not yet merged):
for now, install only bundles you trust.
