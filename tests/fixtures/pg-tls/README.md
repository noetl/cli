# Postgres TLS live test

`./run-live.sh` generates a fresh throwaway PKI in a temp dir
(`./gen-certs.sh`: a test CA and a server certificate for `DNS:localhost`
only, so `127.0.0.1` is a "wrong host"), starts `postgres:16` with `ssl=on`
and a `pg_hba.conf` that only has `hostssl` lines, exports the
`NOETL_PG_TLS_TEST_*` variables and runs

    cargo test -p noetl --test postgres_tls_live -- --include-ignored

then removes the container and the temp dir. Nothing is committed but the
scripts: no keys or certificates. Needs docker (or `DOCKER=podman`),
openssl and cargo. The host port defaults to 55432 (`PG_TLS_PORT`).

The tests run `kind: postgres` playbooks through the CLI runner with the
connection in a local credential: `sslmode=verify-full` + `sslrootcert`
(URL and JSON credential) connects, `verify-full` against a name the
certificate does not cover fails with a certificate error that contains
neither the password nor the DSN, `verify-full` against an unrelated CA
(`other-ca.pem`, `NOETL_PG_TLS_TEST_OTHER_CA`) fails the same way,
`verify-ca` with the right CA connects even under the wrong name,
`sslmode=require` connects without verification, `PGSSLMODE` /
`PGSSLROOTCERT` (with the other `PG*` variables, no credential) connect, and
no `sslmode` stays plaintext (refused by the server: `no pg_hba.conf entry
... no encryption`).
