# Signed bundles

A publisher signs a bundle's manifest with an ML-DSA-87 key (FIPS 204, the
same scheme NoETL instance identities use, under its own context string
`noetl-bundle/v1`). The manifest pins every file by sha256, so the signature
covers the whole bundle. The bundle id is the same signed or unsigned.

```bash
noetl key new --publisher -o release.key     # mode 0600; keep it secret
noetl key id release.key                     # np-… : the publisher id
noetl compile flows/ --entry main.yaml -o app.noetl --sign release.key
noetl bundle sign app.noetl --key release.key   # or sign an existing bundle
noetl bundle inspect app.noetl                  # signed: np-… (signature verified)
```

The signature travels inside the bundle as `signature.json` (after
`manifest.json`). A bundle whose signature does not verify is always refused,
whatever the policy.

## Trust policy

A trusted-keys file lists one publisher id per line (`#` comments):

```
# release pipeline
np-0123456789abcdef0123456789abcdef
```

| Setting | Effect |
|---|---|
| none | any bundle runs; a present signature must verify |
| `--trusted-keys FILE` (or `NOETL_TRUSTED_KEYS=FILE`) | only bundles signed by a listed publisher run; unsigned bundles are refused (otherwise deleting `signature.json` would get around the list) |
| `--require-signed` (or `NOETL_REQUIRE_SIGNED=1`) | states the above explicitly; an error without trusted keys |

A trusted-keys file that lists no publisher is an error. A flag wins over
the environment.

The flags exist on `noetl run`, `noetl serve` and `noetl subscribe`. The policy is
checked whenever a bundle is mounted (`noetl run x.noetl`, `--bundle`,
`--plugins-dir`, `dispatch.playbook`, `plugin://`) and by
`noetl plugin install`. If the environment settings are invalid (`NOETL_TRUSTED_KEYS` names a file
that cannot be read or lists nobody, or `NOETL_REQUIRE_SIGNED` is set without
keys), every bundle is refused, signed or not (fail closed).

Signing proves who published a bundle, not what it may do: capability
enforcement is separate.
