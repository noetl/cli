# Changelog

All notable changes to this project will be documented in this file.

## [9.28.0](https://github.com/noetl/cli/compare/v9.27.0...v9.28.0) (2026-12-28)

### Features

* add local object_store tool and keychain side-table scanning ([#196](https://github.com/noetl/cli/issues/196)) ([e8884d3](https://github.com/noetl/cli/commit/e8884d3ac184d9abcbf49ab0d928ab35fe6c9987))

## [9.27.0](https://github.com/noetl/cli/compare/v9.26.3...v9.27.0) (2026-12-20)

### Features

* replace local template renderer with minijinja for server parity ([#195](https://github.com/noetl/cli/issues/195)) ([aa8a17b](https://github.com/noetl/cli/commit/aa8a17b3e9363b0034329ffb5ead690470e56608)), closes [#130](https://github.com/noetl/cli/issues/130)

## [9.26.3](https://github.com/noetl/cli/compare/v9.26.2...v9.26.3) (2026-12-19)

### Bug Fixes

* redact sensitive HTTP response headers locally (audit F17) ([#194](https://github.com/noetl/cli/issues/194)) ([c1b5018](https://github.com/noetl/cli/commit/c1b50186cb88b0bec655ea7f36cffca81536c3b3)), closes [noetl/tools#142](https://github.com/noetl/tools/issues/142) [noetl/cli#133](https://github.com/noetl/cli/issues/133) [#188](https://github.com/noetl/cli/issues/188) [noetl/noetl#84](https://github.com/noetl/noetl/issues/84)

## [9.26.2](https://github.com/noetl/cli/compare/v9.26.1...v9.26.2) (2026-12-18)

### Bug Fixes

* write config.yaml with 0600 permissions (audit F8) ([#193](https://github.com/noetl/cli/issues/193)) ([d7195a3](https://github.com/noetl/cli/commit/d7195a3cc26e23a8a6f76fc5b29aabc3ff74ef80)), closes [noetl/noetl#84](https://github.com/noetl/noetl/issues/84)

## [9.26.1](https://github.com/noetl/cli/compare/v9.26.0...v9.26.1) (2026-12-18)

### Bug Fixes

* refuse step spec.policy.admit in the local runtime ([#113](https://github.com/noetl/cli/issues/113)) ([#192](https://github.com/noetl/cli/issues/192)) ([a0ac968](https://github.com/noetl/cli/commit/a0ac968613da8130053d85c77abd490f9f1179c2))

## [9.26.0](https://github.com/noetl/cli/compare/v9.25.0...v9.26.0) (2026-12-14)

### Features

* bind the server's steps.<name> and <step>.data result aliases locally ([#191](https://github.com/noetl/cli/issues/191)) ([44d2df7](https://github.com/noetl/cli/commit/44d2df77e3e41e09d56e0ad47a22432303b80096)), closes [#131](https://github.com/noetl/cli/issues/131)

## [9.25.0](https://github.com/noetl/cli/compare/v9.24.0...v9.25.0) (2026-12-13)

### Features

* run kind: python steps locally with worker parity ([#190](https://github.com/noetl/cli/issues/190)) ([bb1315c](https://github.com/noetl/cli/commit/bb1315c867d602cad39967c68b733ac9128e8db0))

## [9.24.0](https://github.com/noetl/cli/compare/v9.23.0...v9.24.0) (2026-12-13)

### Features

* local tool results carry the worker's canonical shape ([#189](https://github.com/noetl/cli/issues/189)) ([d5d6ecc](https://github.com/noetl/cli/commit/d5d6ecc2e38b3744775162b05b47efaed6f2adeb)), closes [#133](https://github.com/noetl/cli/issues/133)

## [9.23.0](https://github.com/noetl/cli/compare/v9.22.1...v9.23.0) (2026-12-13)

### Features

* local shell/http parity and HTTP basic/bare auth ([#188](https://github.com/noetl/cli/issues/188)) ([b70137e](https://github.com/noetl/cli/commit/b70137e5819e41cf5859f8f885095a9b5d72d7be))

## [9.22.1](https://github.com/noetl/cli/compare/v9.22.0...v9.22.1) (2026-12-12)

### Bug Fixes

* surface scrubbed shell output on failure; bare auth aliases fall back to root keychain ([#187](https://github.com/noetl/cli/issues/187)) ([5ca4bdd](https://github.com/noetl/cli/commit/5ca4bdd1f64da1fc9d96046a61674c3dbcd9a59c)), closes [#185](https://github.com/noetl/cli/issues/185) [#186](https://github.com/noetl/cli/issues/186)

## [9.22.0](https://github.com/noetl/cli/compare/v9.21.0...v9.22.0) (2026-12-12)

### Features

* root playbook keychain: resolution in local mode ([#184](https://github.com/noetl/cli/issues/184)) ([c909017](https://github.com/noetl/cli/commit/c9090173b8e87852e6794ea5ccd9116cc383a9ae))

## [9.21.0](https://github.com/noetl/cli/compare/v9.20.0...v9.21.0) (2026-12-12)

### Features

* Pub/Sub publish and extend in kind: subscription (noetl-tools 6.4.0) ([#183](https://github.com/noetl/cli/issues/183)) ([7419f71](https://github.com/noetl/cli/commit/7419f71197040b2000cc33702ab4c5e7c8a85153)), closes [#182](https://github.com/noetl/cli/issues/182)
* signed bundles, capability enforcement, local kind: wasm and the wasm module cache ([#181](https://github.com/noetl/cli/issues/181)) ([e81c6a6](https://github.com/noetl/cli/commit/e81c6a6114af31ba1470be3461f963f2ae1eae44)), closes [#175](https://github.com/noetl/cli/issues/175) [#176](https://github.com/noetl/cli/issues/176) [#179](https://github.com/noetl/cli/issues/179) [#180](https://github.com/noetl/cli/issues/180)

## [9.20.0](https://github.com/noetl/cli/compare/v9.19.0...v9.20.0) (2026-12-11)

### Features

* **serve:** Google OIDC webhook auth and Pub/Sub push routes ([#168](https://github.com/noetl/cli/issues/168)) ([1af6ab6](https://github.com/noetl/cli/commit/1af6ab6b3f01da976555356694225f2f1e3c0acf))

## [9.19.0](https://github.com/noetl/cli/compare/v9.18.0...v9.19.0) (2026-12-10)

### Features

* serve and subscribe compiled bundles, plugins, and the noetl-wasm-host crate ([#173](https://github.com/noetl/cli/issues/173)) ([000f9fb](https://github.com/noetl/cli/commit/000f9fb7a63c6b326465d85d09ced11d5d7e7596)), closes [#170](https://github.com/noetl/cli/issues/170) [#171](https://github.com/noetl/cli/issues/171) [#172](https://github.com/noetl/cli/issues/172) [#174](https://github.com/noetl/cli/issues/174) [#177](https://github.com/noetl/cli/issues/177) [#178](https://github.com/noetl/cli/issues/178)

## [9.18.0](https://github.com/noetl/cli/compare/v9.17.0...v9.18.0) (2026-12-10)

### Features

* **run:** noetl run x.noetl runs a compiled bundle from memory ([#169](https://github.com/noetl/cli/issues/169)) ([7c4b80e](https://github.com/noetl/cli/commit/7c4b80e907c812fb03e3e7e7a6dc36cd00d9555d))

## [9.17.0](https://github.com/noetl/cli/compare/v9.16.0...v9.17.0) (2026-12-10)

### Features

* **compile:** noetl compile writes a deterministic .noetl bundle ([#167](https://github.com/noetl/cli/issues/167)) ([eb273ca](https://github.com/noetl/cli/commit/eb273ca4cc1949cfe92e6a3c327d785e3e75bb67))

## [9.16.0](https://github.com/noetl/cli/compare/v9.15.4...v9.16.0) (2026-12-10)

### Features

* **run:** --profile shows where a local run spends its time ([#166](https://github.com/noetl/cli/issues/166)) ([5369af5](https://github.com/noetl/cli/commit/5369af51205a3843a0230218ebccf9fbf675469a))

## [9.15.4](https://github.com/noetl/cli/compare/v9.15.3...v9.15.4) (2026-12-10)

### Performance Improvements

* **run:** cache the local preflight per playbook path and content ([#165](https://github.com/noetl/cli/issues/165)) ([7766f22](https://github.com/noetl/cli/commit/7766f2250f3e4da6cd4dc2e9411d1a0b409a7f07))

## [9.15.3](https://github.com/noetl/cli/compare/v9.15.2...v9.15.3) (2026-12-10)

### Performance Improvements

* **condition:** build the rhai condition engine once per process ([#164](https://github.com/noetl/cli/issues/164)) ([4698993](https://github.com/noetl/cli/commit/4698993fdb037d2808660ab28d26e5f798b69c26))

## [9.15.2](https://github.com/noetl/cli/compare/v9.15.1...v9.15.2) (2026-12-10)

### Performance Improvements

* **http:** reuse one HTTP client per runtime across steps ([#163](https://github.com/noetl/cli/issues/163)) ([641f5bd](https://github.com/noetl/cli/commit/641f5bd2c60b81a0cb26de422077a72590c97cf8))

## [9.15.1](https://github.com/noetl/cli/compare/v9.15.0...v9.15.1) (2026-12-10)

### Performance Improvements

* **template:** compile the token regexes once per process ([#162](https://github.com/noetl/cli/issues/162)) ([56e1628](https://github.com/noetl/cli/commit/56e16280be1bd12670f125eea196d8c9a40230bb))

## [9.15.0](https://github.com/noetl/cli/compare/v9.14.0...v9.15.0) (2026-12-10)

### Features

* **local:** run kind: subscription (bounded poll) in the local runtime ([#161](https://github.com/noetl/cli/issues/161)) ([c170cd4](https://github.com/noetl/cli/commit/c170cd4a09499c7aaca99c315d857f296186c283))

## [9.14.0](https://github.com/noetl/cli/compare/v9.13.0...v9.14.0) (2026-12-10)

### Features

* **subscribe:** subscriptions and webhooks in one daemon ([#160](https://github.com/noetl/cli/issues/160)) ([46b722f](https://github.com/noetl/cli/commit/46b722fe6fa1575c1b85437cfeaf799696740c25))

## [9.13.0](https://github.com/noetl/cli/compare/v9.12.0...v9.13.0) (2026-12-10)

### Features

* **serve:** per-route webhook rate and concurrency limits ([#159](https://github.com/noetl/cli/issues/159)) ([98a8ed8](https://github.com/noetl/cli/commit/98a8ed8061039276acd7cff5b2ee9cd9a3a47ab9))

## [9.12.0](https://github.com/noetl/cli/compare/v9.11.0...v9.12.0) (2026-12-10)

### Features

* **serve:** webhook idempotency keys ([#158](https://github.com/noetl/cli/issues/158)) ([356c741](https://github.com/noetl/cli/commit/356c741b96268a3b666f48786e6ecce51c9d939d))

## [9.11.0](https://github.com/noetl/cli/compare/v9.10.1...v9.11.0) (2026-12-10)

### Features

* **serve:** async webhooks, persistence policy and retention ([#157](https://github.com/noetl/cli/issues/157)) ([23214ab](https://github.com/noetl/cli/commit/23214ab5a611448b9f9ed4fc70ef4efb7579ae92))

## [9.10.1](https://github.com/noetl/cli/compare/v9.10.0...v9.10.1) (2026-12-10)

### Bug Fixes

* noetl-tools 6.2.2, plain INSERT ... RETURNING in the webhook example ([#156](https://github.com/noetl/cli/issues/156)) ([25a8296](https://github.com/noetl/cli/commit/25a8296063a9d3d2074a0297c26d3e9cc9687728))

## [9.10.0](https://github.com/noetl/cli/compare/v9.9.0...v9.10.0) (2026-12-10)

### Features

* serve image target, serve --check and a Cloud Run guide ([#155](https://github.com/noetl/cli/issues/155)) ([8fbcda7](https://github.com/noetl/cli/commit/8fbcda74d65a6c10e75bf78a481649d0e53237e1))

## [9.9.0](https://github.com/noetl/cli/compare/v9.8.0...v9.9.0) (2026-12-10)

### Features

* **serve:** HMAC webhook auth with replay window and secret rotation ([#154](https://github.com/noetl/cli/issues/154)) ([836c826](https://github.com/noetl/cli/commit/836c82644104646ff19f7b0dec5dc91e5a437167))

## [9.8.0](https://github.com/noetl/cli/compare/v9.7.0...v9.8.0) (2026-12-10)

### Features

* **serve:** webhook routes (sync, per-route bearer auth) ([#153](https://github.com/noetl/cli/issues/153)) ([d0e68bb](https://github.com/noetl/cli/commit/d0e68bbc29a817b742eb8e3ffe754a8ab0952aad))

## [9.7.0](https://github.com/noetl/cli/compare/v9.6.2...v9.7.0) (2026-12-10)

### Features

* **serve:** service-mode flags (--port/PORT, --strict, --no-rescan, /readyz) ([#152](https://github.com/noetl/cli/issues/152)) ([0be260e](https://github.com/noetl/cli/commit/0be260ef3ddeb9eabd65832ea4ab2e0068149719))

## [9.6.2](https://github.com/noetl/cli/compare/v9.6.1...v9.6.2) (2026-12-10)

### Bug Fixes

* **serve:** handle SIGTERM, scrub tracing output and cap the shutdown drain ([#151](https://github.com/noetl/cli/issues/151)) ([8923a6d](https://github.com/noetl/cli/commit/8923a6dcf9f2efc91d5e20efaa2f23e5a0727b35))

## [9.6.1](https://github.com/noetl/cli/compare/v9.6.0...v9.6.1) (2026-12-10)

### Bug Fixes

* **subscribe:** defang template markers in message-derived workload ([#150](https://github.com/noetl/cli/issues/150)) ([9931afa](https://github.com/noetl/cli/commit/9931afa4baed2932ccdd9bd74946df2a6ae52a08))

## [9.6.0](https://github.com/noetl/cli/compare/v9.5.0...v9.6.0) (2026-12-10)

### Features

* postgres TLS (sslmode) and connection pool reuse in the local runtime ([#149](https://github.com/noetl/cli/issues/149)) ([da8b8b5](https://github.com/noetl/cli/commit/da8b8b55f679c19dfe8559d3ed66356ae1ea12b5))

## [9.5.0](https://github.com/noetl/cli/compare/v9.4.0...v9.5.0) (2026-12-10)

### Features

* scrub resolved secret values from persisted and printed output ([#148](https://github.com/noetl/cli/issues/148)) ([98e4a44](https://github.com/noetl/cli/commit/98e4a4466848e38082f21dbc559b83ae9b9c4e76))

## [9.4.0](https://github.com/noetl/cli/compare/v9.3.0...v9.4.0) (2026-12-09)

### Features

* resolve gsm:// credential references from Google Secret Manager ([#147](https://github.com/noetl/cli/issues/147)) ([9895ca6](https://github.com/noetl/cli/commit/9895ca675edac2a2c2396d4a6760fb241a2f4ade))

## [9.3.0](https://github.com/noetl/cli/compare/v9.2.2...v9.3.0) (2026-12-09)

### Features

* run kind: postgres in the local runtime ([#146](https://github.com/noetl/cli/issues/146)) ([ce1c1c2](https://github.com/noetl/cli/commit/ce1c1c2fbb37a036a1152ec237025e8731dcc2c5)), closes [#145](https://github.com/noetl/cli/issues/145)

## [9.2.2](https://github.com/noetl/cli/compare/v9.2.1...v9.2.2) (2026-12-09)

### Bug Fixes

* stop printing the full session token from auth login (F7) ([#143](https://github.com/noetl/cli/issues/143)) ([323cd40](https://github.com/noetl/cli/commit/323cd4003872453f7bbbe19999ff145d02ced689)), closes [noetl/noetl#84](https://github.com/noetl/noetl/issues/84)

## [9.2.1](https://github.com/noetl/cli/compare/v9.2.0...v9.2.1) (2026-12-07)

### Bug Fixes

* escape template closers so a second render does not panic ([48a5b43](https://github.com/noetl/cli/commit/48a5b43ecb7fe7a2c0a6f2c75a1ace8aff55796f))
* reject retired tool kinds in server-mode validation ([a4b5fef](https://github.com/noetl/cli/commit/a4b5fefa5319f44e37a76dfc6e7e5a0905fc885f))

## [9.2.0](https://github.com/noetl/cli/compare/v9.1.2...v9.2.0) (2026-12-06)

### Features

* **core:** re-pin noetl-orchestrate-core to =0.3.1 (templated numeric loop/frame fields) ([97d30b3](https://github.com/noetl/cli/commit/97d30b3cab002a2b50d9c60612072893c87fb265)), closes [noetl/server#617](https://github.com/noetl/server/issues/617)

## [9.1.2](https://github.com/noetl/cli/compare/v9.1.1...v9.1.2) (2026-12-05)

### Bug Fixes

* **local:** scope-aware metadata guard findings; namespace-named steps no longer exempt skipped arcs ([5d316d6](https://github.com/noetl/cli/commit/5d316d649f5c2df20e3084cef7ec94cae6458e2f)), closes [#132](https://github.com/noetl/cli/issues/132)

## [9.1.1](https://github.com/noetl/cli/compare/v9.1.0...v9.1.1) (2026-12-05)

### Bug Fixes

* **local:** guard layers replace a name's descendants, namespace-named steps win ([b7918dd](https://github.com/noetl/cli/commit/b7918dd464835b3e2939655534b649b8ec29d394)), closes [#138](https://github.com/noetl/cli/issues/138)
* **local:** guard names follow the server's context precedence and array paths ([1d54caa](https://github.com/noetl/cli/commit/1d54caac82d6d8559a1070bfe0144b5412bbc345)), closes [#138](https://github.com/noetl/cli/issues/138) [#132](https://github.com/noetl/cli/issues/132)
* **local:** guards see the names the server's guard context binds ([53d2252](https://github.com/noetl/cli/commit/53d2252f5fa74e6087d2b50b1474be27d3d8773d)), closes [#132](https://github.com/noetl/cli/issues/132)
* **local:** run metadata and whole-namespace field reads in guards are always findings ([6c0b429](https://github.com/noetl/cli/commit/6c0b42945b3f9dbdd7f32b18e97495081de59f41))
* **local:** set and target args win in the next guard, loop results index ([7637c5a](https://github.com/noetl/cli/commit/7637c5aceadf4fa04ea962727ea125bfd75e15cc))
* **local:** target args and arc set no longer replace a durable set value ([a3ce6f0](https://github.com/noetl/cli/commit/a3ce6f041db614ae1e7014a348d4a3bc5b4b8e7c))
* **local:** transition overlays end with the target; namespace steps exempt only their own arcs ([9432a7e](https://github.com/noetl/cli/commit/9432a7e1cdc3b0900c3c4b207bc1d985bce0f897))

## [9.1.0](https://github.com/noetl/cli/compare/v9.0.0...v9.1.0) (2026-12-05)

### Features

* **instance:** --reach and --endpoint on register/serve, for a push receiver served elsewhere ([d2e0abd](https://github.com/noetl/cli/commit/d2e0abdea5eb4d7a44863897ee743f8529bc6f59)), closes [noetl/ai-meta#544](https://github.com/noetl/ai-meta/issues/544)
* **instance:** `noetl instance enroll` and push delivery in `serve` ([2eaed40](https://github.com/noetl/cli/commit/2eaed404cd105650660d20932bfda8fc458c77d8)), closes [noetl/ai-meta#544](https://github.com/noetl/ai-meta/issues/544)
* **local:** bind the server's steps.<name> and <name>.data result aliases ([fd7752a](https://github.com/noetl/cli/commit/fd7752a6a9cd184d4aec76984c9d79b8e615f925)), closes [#2](https://github.com/noetl/cli/issues/2) [#131](https://github.com/noetl/cli/issues/131)

### Bug Fixes

* **local:** bind absorbed fan-out results, drop stale aliases, keep a steps-named step's fields ([05cc8af](https://github.com/noetl/cli/commit/05cc8af253cf452ce767ad01d9f7f43926ba6b5d)), closes [#137](https://github.com/noetl/cli/issues/137)
* **local:** bracket-form alias findings, clean rebinding, steps-named step ([e01f079](https://github.com/noetl/cli/commit/e01f0798187de5a78018b65f8d52c1b188c59099)), closes [#137](https://github.com/noetl/cli/issues/137)
* **local:** drop a re-run step's stale flattened fields on rebind ([301ec94](https://github.com/noetl/cli/commit/301ec94e3803e2cd84b293280214c6fcfee52aa7))
* **local:** flatten task-sequence results, report steps.<name> as the server envelope ([3bfe495](https://github.com/noetl/cli/commit/3bfe49566915fcdac99cd9d2b5c0cb2baa027857)), closes [noetl/cli#131](https://github.com/noetl/cli/issues/131)
* **local:** keep a steps-named step's steps.result across a step named result ([2bc3901](https://github.com/noetl/cli/commit/2bc390185ff8a9094f3847fae6b89a0d495ccf05))
* **local:** report and resolve step names colliding with a result alias ([f2a7cf3](https://github.com/noetl/cli/commit/f2a7cf3ec98df576cfbb640e2ceaecbc24fb18f6)), closes [#2](https://github.com/noetl/cli/issues/2)
* **local:** track step-result key ownership instead of value equality ([9b9a1f6](https://github.com/noetl/cli/commit/9b9a1f60fc4355a13ea38338c514e55764f42db2))

## [9.0.0](https://github.com/noetl/cli/compare/v8.0.1...v9.0.0) (2026-12-05)

### ⚠ BREAKING CHANGES

* **cli:** playbooks that ran on 8.x can now fail or warn:
a fan-in join inside a loop is refused before any step runs;
--strict also refuses keychain, steps.*/.data aliases,
no_next_is_error/policy, tool-less steps and unknown auth keys;
relational conditions such as {{ n > 5 }} or n>5 are errors instead of
silently truthy; multiline shell commands run as one shell; diamond joins
(outside loops) and duplicate next targets run once; `start` wins over
executor.entry_step; guards on names nothing binds are false and mixed
text-plus-template guards are truthy as on the server; structured tool
configs and set values render typed ("02134" is sent as 2134); DuckDB
takes command: and typed params and reports its default database; loop
in: text follows the server; workload and arg context, router-arc args
and false-guard handling follow the server; `noetl schema` has a new $id and requires step
tool; noetl::playbook_runner no longer re-exports Playbook/Step/
StepSpec/NextArc and noetl-executor 0.19.0 drops its document model.

### Features

* **cli:** parse and validate playbooks with the server's DSL crate ([8215838](https://github.com/noetl/cli/commit/8215838963d723cdd3db6900dd5d533966443b07))

## [8.0.1](https://github.com/noetl/cli/compare/v8.0.0...v8.0.1) (2026-12-05)

### Bug Fixes

* **executor:** bump noetl-executor to 0.17.0 for the typed case then-block API ([a878050](https://github.com/noetl/cli/commit/a878050e7e81601b5041c81271823ac74c6b8b50))
* **local:** keep line/column in playbook parse errors after the shell alias merge ([c6757a1](https://github.com/noetl/cli/commit/c6757a10c49eba354b0d4bfdf6d0f8051691557d)), closes [noetl/cli#122](https://github.com/noetl/cli/issues/122) [#126](https://github.com/noetl/cli/issues/126)
* **local:** review r2: strict case entries, refuse pipe: null, typed args in schema ([f619f14](https://github.com/noetl/cli/commit/f619f142c5669f2fa0ee2229fd7997e453956968)), closes [#5](https://github.com/noetl/cli/issues/5)
* **local:** review r3: case unknown keys warn, case targets checked at load, schema matches ([34dc6e4](https://github.com/noetl/cli/commit/34dc6e4e8e828aa30611c50c0dd072cb2be5a2c0))
* **local:** review r4: quiet beats verbose in case runs; schema refuses pipe ([8ddb07e](https://github.com/noetl/cli/commit/8ddb07e82716f02cdb14e0e5b79be9529d70f5b8))
* **local:** review r7: removal in 9.0.0; locations survive the shim; else routes once ([bee9d40](https://github.com/noetl/cli/commit/bee9d402fcfe0f31c17545898befc32b59b409c3))
* **local:** review r8: non-string unknown keys warn; case pipe guidance; vars timeline ([59d2bc2](https://github.com/noetl/cli/commit/59d2bc2dbf5c623a5b9a63e735d9f2daf0f5661d))
* **local:** review: strict case routes, recursive empty-route checks, minItems in the schema ([12a0eed](https://github.com/noetl/cli/commit/12a0eed01b3895d41894e92dff8964d0df6cccaf)), closes [#5](https://github.com/noetl/cli/issues/5)
* **local:** route case then-lists and reject malformed then blocks at load time ([cbf5fde](https://github.com/noetl/cli/commit/cbf5fde6f411ade1edd8ff961e605b747ac6dc88))
* **schema:** review r5: case schema mirrors parser dispatch ([59fd46e](https://github.com/noetl/cli/commit/59fd46e0e6a78aee843781062df8f51615f0746e))

## [8.0.0](https://github.com/noetl/cli/compare/v7.0.0...v8.0.0) (2026-12-05)

### ⚠ BREAKING CHANGES

* **deps:** build noetl-executor and the noetl bin against noetl-tools 6

### Bug Fixes

* **deps:** build noetl-executor and the noetl bin against noetl-tools 6 ([42e6f7a](https://github.com/noetl/cli/commit/42e6f7a43c640e861c7b3b9f90f9c68ba1365558))

## [7.0.0](https://github.com/noetl/cli/compare/v6.4.7...v7.0.0) (2026-12-05)

### ⚠ BREAKING CHANGES

* **cli:** retire Python server/worker start; safe stop; bundle Rust server/worker binaries in releases

### Bug Fixes

* **cli:** exact per-component PID identity, rechecked before each signal; retirement message before config load; docs ([7098337](https://github.com/noetl/cli/commit/70983379a5bc214562c227db43815d3d6361caec))
* **cli:** hide deprecated noetl k8s and point deploy docs at kind/GKE manifests ([ffbb573](https://github.com/noetl/cli/commit/ffbb573f71fc155345f3acd8d9209ed48ce15a93)), closes [#4](https://github.com/noetl/cli/issues/4)
* **cli:** retire Python server/worker start; safe stop; bundle Rust server/worker binaries in releases ([28c5684](https://github.com/noetl/cli/commit/28c5684a7504949e42c670413a9ab4969285d4e2))

## [6.4.7](https://github.com/noetl/cli/compare/v6.4.6...v6.4.7) (2026-12-05)

### Bug Fixes

* **local:** accept command as an alias for cmds in shell steps; refuse --runtime distributed for executor.profile: local ([87fa3bf](https://github.com/noetl/cli/commit/87fa3bf34ad07b8985c5f80c7d7bd75c4f590824))
* **run:** fail closed when a distributed playbook file can't be read or parsed ([47ced8d](https://github.com/noetl/cli/commit/47ced8deb44ccbd7b4f9a26225ea53d511ebcdcd))

## [6.4.6](https://github.com/noetl/cli/compare/v6.4.5...v6.4.6) (2026-12-05)

### Bug Fixes

* **local:** address review: warn instead of refusing server-valid next shapes; split set diagnostics ([08da00f](https://github.com/noetl/cli/commit/08da00f702c1aecbc6c05395d8d121564b38f7b8)), closes [#6](https://github.com/noetl/cli/issues/6)
* **local:** review r2: server-shaped router errors, unknown target keys, validate next targets up front ([d9cdf51](https://github.com/noetl/cli/commit/d9cdf516cb03b60ab02fc1868a9012889328c999))
* **local:** warn about loop, set, case and vars the local runtime ignores; route a bare next ([4bfa0b2](https://github.com/noetl/cli/commit/4bfa0b2ef47a6778999be5697a11b70c96c24929))

## [6.4.5](https://github.com/noetl/cli/compare/v6.4.4...v6.4.5) (2026-11-30)

### Bug Fixes

* **when:** parse unary not and not in; split and/or outside quotes and brackets ([915907f](https://github.com/noetl/cli/commit/915907f28661d5eb3421941e8a2456767a906798)), closes [#119](https://github.com/noetl/cli/issues/119)

## [6.4.4](https://github.com/noetl/cli/compare/v6.4.3...v6.4.4) (2026-11-30)

### Bug Fixes

* **local:** compound when: and/or no longer fires when false ([#119](https://github.com/noetl/cli/issues/119)) ([0dec343](https://github.com/noetl/cli/commit/0dec343b68b33975b980a03fe6527478dd30a05a)), closes [#112](https://github.com/noetl/cli/issues/112)

## [6.4.3](https://github.com/noetl/cli/compare/v6.4.2...v6.4.3) (2026-11-29)

### Bug Fixes

* **local:** take noetl-tools 4.7.2 so a rhai step stops costing ~250 ms ([d910a3e](https://github.com/noetl/cli/commit/d910a3ec06efa195f6e324fab38bb91f59374cea)), closes [noetl/tools#123](https://github.com/noetl/tools/issues/123) [noetl/ai-meta#594](https://github.com/noetl/ai-meta/issues/594)

## [6.4.2](https://github.com/noetl/cli/compare/v6.4.1...v6.4.2) (2026-11-27)

### Bug Fixes

* **status:** show the server status for finished executions, not RUNNING ([86fbcb3](https://github.com/noetl/cli/commit/86fbcb3c082af7d34cc9414a31497e015cd8ecf5))

## [6.4.1](https://github.com/noetl/cli/compare/v6.4.0...v6.4.1) (2026-11-15)

### Bug Fixes

* **local:** sink writes the most recent step's result, not an arbitrary one ([4b25321](https://github.com/noetl/cli/commit/4b25321c33ac9cfb7207085e18ab515d358aa9a3))

## [6.4.0](https://github.com/noetl/cli/compare/v6.3.0...v6.4.0) (2026-11-11)

### Features

* **local:** refuse a cross-instance playbook reference by name ([388dd4b](https://github.com/noetl/cli/commit/388dd4bb029fc3d2f753a2dc20e7e4ce09a99f71)), closes [noetl/ai-meta#548](https://github.com/noetl/ai-meta/issues/548)

## [6.3.0](https://github.com/noetl/cli/compare/v6.2.0...v6.3.0) (2026-11-11)

### Features

* **serve:** durable agent tasks with --task-db (SQLite) ([770636f](https://github.com/noetl/cli/commit/770636f2f37d428eefea570271dc84b00e0dddd6))

## [6.2.0](https://github.com/noetl/cli/compare/v6.1.0...v6.2.0) (2026-11-11)

### Features

* **serve:** playbooks as an MCP server and as agents on the local runtime and daemon ([be96e27](https://github.com/noetl/cli/commit/be96e2731dbdb566991e769f5418743df0d4ae5b)), closes [noetl/ai-meta#539](https://github.com/noetl/ai-meta/issues/539)

## [6.1.0](https://github.com/noetl/cli/compare/v6.0.0...v6.1.0) (2026-11-11)

### Features

* **run:** kind: mcp and external agents on the local runtime and daemon ([65aa8eb](https://github.com/noetl/cli/commit/65aa8ebe7559315aabdb27a1cbeb37c1c4cb3ec7)), closes [noetl/tools#118](https://github.com/noetl/tools/issues/118) [noetl/ai-meta#539](https://github.com/noetl/ai-meta/issues/539)

## [6.0.0](https://github.com/noetl/cli/compare/v5.7.0...v6.0.0) (2026-11-10)

### ⚠ BREAKING CHANGES

* **local:** a local run of a playbook containing a tool kind the local
runtime cannot execute now exits non-zero instead of skipping those steps.
There is no opt-out switch; this was approved by the owner (build plan

### Features

* **local:** fail on unsupported tool kinds instead of skipping them ([e5753e4](https://github.com/noetl/cli/commit/e5753e490fffd8f7babf38b3ff0164b06fe60e5f)), closes [noetl/ai-meta#544](https://github.com/noetl/ai-meta/issues/544) [noetl/ai-meta#539](https://github.com/noetl/ai-meta/issues/539)

## [5.7.0](https://github.com/noetl/cli/compare/v5.6.0...v5.7.0) (2026-11-10)

### Features

* **instance:** `noetl instance` — identity, register, discover, hand off and serve ([d3b0278](https://github.com/noetl/cli/commit/d3b0278f3051693c4b9a825869f3bb066646ecc8)), closes [noetl/ai-meta#544](https://github.com/noetl/ai-meta/issues/544)

## [5.6.0](https://github.com/noetl/cli/compare/v5.5.0...v5.6.0) (2026-11-10)

### Features

* **local:** kind: playbook returns the child's result with return_result ([de3844e](https://github.com/noetl/cli/commit/de3844eb04a88aa5fa9f4f586ec5f47b3548c388)), closes [noetl/ai-meta#136](https://github.com/noetl/ai-meta/issues/136) [noetl/ai-meta#539](https://github.com/noetl/ai-meta/issues/539)

## [5.5.0](https://github.com/noetl/cli/compare/v5.4.0...v5.5.0) (2026-11-07)

### Features

* **buffer:** R-1.4 local Arrow Feather event buffer and noetl push ([6fc636f](https://github.com/noetl/cli/commit/6fc636f0e762981db85db185b01d6381631542da))

## [5.4.0](https://github.com/noetl/cli/compare/v5.3.2...v5.4.0) (2026-11-07)

### Features

* **subscribe:** pass timer source keys (every, immediate, payload) ([f6f0d0b](https://github.com/noetl/cli/commit/f6f0d0bbd5f74b3d088d0e29bf640de9298b0d92))

## [5.3.2](https://github.com/noetl/cli/compare/v5.3.1...v5.3.2) (2026-10-17)

### Bug Fixes

* render bridged tool steps once in local runs ([a4039a6](https://github.com/noetl/cli/commit/a4039a6104308ac06f0f1569a42d08810dc32719)), closes [noetl/ai-meta#477](https://github.com/noetl/ai-meta/issues/477)

## [5.3.1](https://github.com/noetl/cli/compare/v5.3.0...v5.3.1) (2026-10-17)

### Bug Fixes

* **executor:** render templates in a single pass ([276bceb](https://github.com/noetl/cli/commit/276bceb570f99dbd5927c34055d0d32680e03568)), closes [noetl/ai-meta#474](https://github.com/noetl/ai-meta/issues/474)

## [5.3.0](https://github.com/noetl/cli/compare/v5.2.0...v5.3.0) (2026-10-17)

### Features

* **agent:** pass thinking, effort and prompt_cache to the agent tool ([aa14c37](https://github.com/noetl/cli/commit/aa14c3779c40cd95fe7e8cd8c957ac18f8e2ec54)), closes [noetl/tools#113](https://github.com/noetl/tools/issues/113) [#113](https://github.com/noetl/cli/issues/113)

## [5.2.0](https://github.com/noetl/cli/compare/v5.1.0...v5.2.0) (2026-10-17)

### Features

* **credentials:** local credential store, http auth aliases, and Google OAuth ([dc3f6a1](https://github.com/noetl/cli/commit/dc3f6a1220fabb0ce65a032598e51a0962ebf8a7))

## [5.1.0](https://github.com/noetl/cli/compare/v5.0.3...v5.1.0) (2026-10-16)

### Features

* **agent:** run kind: agent steps in the local runtime ([9ee79bb](https://github.com/noetl/cli/commit/9ee79bbe3d04324685c4081ca9788cf54f1e3ebc))

### Bug Fixes

* **executor:** bump noetl-executor to 0.11.0 for kind: agent ([195f8ed](https://github.com/noetl/cli/commit/195f8edecce776256aa82e1831fc1891e69eb897))

## [5.0.3](https://github.com/noetl/cli/compare/v5.0.2...v5.0.3) (2026-10-04)

### Bug Fixes

* **apt:** build and index arm64, index every version, and stop Release checksumming itself ([d2bffb3](https://github.com/noetl/cli/commit/d2bffb3cf594f6fc48af5751c1706148a836ec92)), closes [noetl/ai-meta#390](https://github.com/noetl/ai-meta/issues/390) [noetl/ai-meta#390](https://github.com/noetl/ai-meta/issues/390)

## [5.0.2](https://github.com/noetl/cli/compare/v5.0.1...v5.0.2) (2026-10-03)

### Bug Fixes

* **executor:** bump 0.10.0 -> 0.10.1 for the lint fixes in this PR ([d6ea04c](https://github.com/noetl/cli/commit/d6ea04c0f93eff92f6ea037e55ad9f11a0b6b10c)), closes [noetl/ai-meta#331](https://github.com/noetl/ai-meta/issues/331) [noetl/ai-meta#331](https://github.com/noetl/ai-meta/issues/331) [noetl/ai-meta#378](https://github.com/noetl/ai-meta/issues/378)

## [5.0.1](https://github.com/noetl/cli/compare/v5.0.0...v5.0.1) (2026-10-03)

### Bug Fixes

* **deps:** ratatui 0.26 -> 0.30 to clear the lru advisory ([65371e3](https://github.com/noetl/cli/commit/65371e3a112fa9684c8f6b333152c4a51bf36f07)), closes [noetl/ai-meta#374](https://github.com/noetl/ai-meta/issues/374) [#378](https://github.com/noetl/cli/issues/378) [noetl/ai-meta#385](https://github.com/noetl/ai-meta/issues/385)
* **deps:** rpassword 3 -> 7, clearing GHSA-2p6r-x3vv-xqm2 ([df5c09f](https://github.com/noetl/cli/commit/df5c09fea3949b97387d5ebf73464a697f74be07)), closes [noetl/ai-meta#385](https://github.com/noetl/ai-meta/issues/385) [noetl/ai-meta#385](https://github.com/noetl/ai-meta/issues/385)

## [5.0.0](https://github.com/noetl/cli/compare/v4.23.4...v5.0.0) (2026-09-16)

### ⚠ BREAKING CHANGES

* noetl-executor 0.10.0 requires noetl-tools 4.x and cannot be
linked alongside noetl-tools 3.x.

### Features

* adopt noetl-tools 4.x; noetl-executor 0.10.0 ([6285bc2](https://github.com/noetl/cli/commit/6285bc2966c975d859aa241bd7d5e5e561a306df)), closes [noetl/ai-meta#330](https://github.com/noetl/ai-meta/issues/330) [noetl/cli#88](https://github.com/noetl/cli/issues/88) [noetl/ai-meta#330](https://github.com/noetl/ai-meta/issues/330)

## [4.23.4](https://github.com/noetl/cli/compare/v4.23.3...v4.23.4) (2026-09-08)

### Bug Fixes

* **release:** refuse a release that would publish nothing new ([#331](https://github.com/noetl/cli/issues/331)) ([9c600ab](https://github.com/noetl/cli/commit/9c600ab60ba96318ba70c33a2f0142162e2e35d7)), closes [noetl/ai-meta#328](https://github.com/noetl/ai-meta/issues/328) [#330](https://github.com/noetl/cli/issues/330) [#328](https://github.com/noetl/cli/issues/328)

## [4.23.3](https://github.com/noetl/cli/compare/v4.23.2...v4.23.3) (2026-09-07)

### Bug Fixes

* **executor:** bump the member crate to 0.9.1 so the [#328](https://github.com/noetl/cli/issues/328) fix can publish ([2793ec4](https://github.com/noetl/cli/commit/2793ec413d99b853ab9a13680e9916554585ac8a))

## [4.23.2](https://github.com/noetl/cli/compare/v4.23.1...v4.23.2) (2026-09-07)

### Bug Fixes

* **executor:** pass through ToolResult.child_execution_id (noetl-tools 3.27) ([1f7bb2a](https://github.com/noetl/cli/commit/1f7bb2a79787132a7886a3903db0b3d179aaba21)), closes [noetl/ai-meta#328](https://github.com/noetl/ai-meta/issues/328) [#326](https://github.com/noetl/cli/issues/326) [noetl/ai-meta#328](https://github.com/noetl/ai-meta/issues/328)

## [4.23.1](https://github.com/noetl/cli/compare/v4.23.0...v4.23.1) (2026-08-31)

### Bug Fixes

* **publish:** bump noetl-executor to 0.9.0 so the crate can publish ([753058d](https://github.com/noetl/cli/commit/753058dee764ba70f32c8a6d7fc324607da30968)), closes [cli#82](https://github.com/noetl/cli/issues/82) [cli#82](https://github.com/noetl/cli/issues/82)

## [4.23.0](https://github.com/noetl/cli/compare/v4.22.0...v4.23.0) (2026-08-31)

### Features

* **playbook:** type the policy, output and loop surface of the document model ([e38441e](https://github.com/noetl/cli/commit/e38441efe074c7b7e4ce5e6f4d6aec908f69a115)), closes [noetl/ai-meta#201](https://github.com/noetl/ai-meta/issues/201) [noetl#699](https://github.com/noetl/noetl/issues/699) [noetl/ai-meta#201](https://github.com/noetl/ai-meta/issues/201)
* **schema:** generate the playbook JSON Schema from the model, and guard it ([879eb89](https://github.com/noetl/cli/commit/879eb89cd84dc868fab754de3e73ad93a8e74a46)), closes [noetl/ai-meta#201](https://github.com/noetl/ai-meta/issues/201) [noetl/ai-meta#201](https://github.com/noetl/ai-meta/issues/201)

## [4.22.0](https://github.com/noetl/cli/compare/v4.21.4...v4.22.0) (2026-08-29)

### Features

* **catalog:** bulk-load as a first-class CLI operation ([1d6b4cf](https://github.com/noetl/cli/commit/1d6b4cf92ade99657d0229ab60c09e5e3c75be26)), closes [noetl/ai-meta#307](https://github.com/noetl/ai-meta/issues/307) [noetl/ai-meta#311](https://github.com/noetl/ai-meta/issues/311)

## [4.21.4](https://github.com/noetl/cli/compare/v4.21.3...v4.21.4) (2026-08-05)

### Bug Fixes

* **cli:** stop recommending the deprecated exec verb in user-facing hints ([0437f9a](https://github.com/noetl/cli/commit/0437f9a061833e37768c6358d71b04eff469a21d)), closes [noetl/ai-meta#193](https://github.com/noetl/ai-meta/issues/193) [noetl/ai-meta#193](https://github.com/noetl/ai-meta/issues/193)

## [4.21.3](https://github.com/noetl/cli/compare/v4.21.2...v4.21.3) (2026-08-05)

### Bug Fixes

* **cli:** gate the per-step progress banner on --quiet ([432d7da](https://github.com/noetl/cli/commit/432d7da5a04c957512b0e7eab319448ee3d0bfbd))

## [4.21.2](https://github.com/noetl/cli/compare/v4.21.1...v4.21.2) (2026-08-05)

### Bug Fixes

* **provider:** surface the fold-coverage warning in the command's own output ([ab5cdf0](https://github.com/noetl/cli/commit/ab5cdf09f7f254285dc544b3b1e8b6d8f5521202)), closes [noetl/ai-meta#191](https://github.com/noetl/ai-meta/issues/191) [tools#93](https://github.com/noetl/tools/issues/93) [noetl/ai-meta#191](https://github.com/noetl/ai-meta/issues/191)

## [4.21.1](https://github.com/noetl/cli/compare/v4.21.0...v4.21.1) (2026-08-05)

### Bug Fixes

* **executor:** make when: conditions deterministic, and stop a false bool firing the arc ([d695c35](https://github.com/noetl/cli/commit/d695c3548a763f8a8dd2ea7150ff9d51917ddb18)), closes [noetl/cli#76](https://github.com/noetl/cli/issues/76) [noetl/ai-meta#231](https://github.com/noetl/ai-meta/issues/231) [noetl/cli#76](https://github.com/noetl/cli/issues/76) [noetl/ai-meta#231](https://github.com/noetl/ai-meta/issues/231)

## [4.21.0](https://github.com/noetl/cli/compare/v4.20.0...v4.21.0) (2026-07-24)

### Features

* **cli:** make the embedded DuckDB engine an opt-in feature ([#74](https://github.com/noetl/cli/issues/74)) ([f013e07](https://github.com/noetl/cli/commit/f013e0784d5dd6f5a4fe96b167cc88ba720b8ea5))

## [4.20.0](https://github.com/noetl/cli/compare/v4.19.0...v4.20.0) (2026-07-24)

### Features

* **cli:** extract the command tree into a library entrypoint ([#73](https://github.com/noetl/cli/issues/73)) ([cdcf4bf](https://github.com/noetl/cli/commit/cdcf4bf2d239eec5765d53aa27e024d958931b2d))

## [4.19.0](https://github.com/noetl/cli/compare/v4.18.0...v4.19.0) (2026-07-15)

### Features

* **cli:** run is canonical; runtime ladder flag>context>local + provenance echo ([70990f0](https://github.com/noetl/cli/commit/70990f060ea603b7c932b17754fb5d85a0dcb09c))

## [4.18.0](https://github.com/noetl/cli/compare/v4.17.0...v4.18.0) (2026-07-15)

### Features

* **provider:** wrong-target guard wiring + git-backed state sink (--facts-out) ([#71](https://github.com/noetl/cli/issues/71)) ([c7dc1e5](https://github.com/noetl/cli/commit/c7dc1e54eba65eff49124cfcbddc77b0053a34db)), closes [noetl/ai-meta#189](https://github.com/noetl/ai-meta/issues/189) [shastaratech/gcp-org-playbooks#12](https://github.com/shastaratech/gcp-org-playbooks/issues/12)

## [4.17.0](https://github.com/noetl/cli/compare/v4.16.0...v4.17.0) (2026-07-14)

### Features

* **provider:** noetl provider {plan,drift,orphans,adopt} CLI verbs ([#68](https://github.com/noetl/cli/issues/68)) ([ca7e19b](https://github.com/noetl/cli/commit/ca7e19b6a3fa38ee1f647ac88cb879de2f7d1ce8)), closes [noetl/ai-meta#189](https://github.com/noetl/ai-meta/issues/189) [noetl/ai-meta#189](https://github.com/noetl/ai-meta/issues/189)

## [4.16.0](https://github.com/noetl/cli/compare/v4.15.1...v4.16.0) (2026-07-14)

### Features

* **provider:** local-mode passthrough for reconcile policy + known_desired ([#66](https://github.com/noetl/cli/issues/66)) ([30fbd06](https://github.com/noetl/cli/commit/30fbd0696ebaa1ed2d859b568142f18643cd083d)), closes [noetl/ai-meta#189](https://github.com/noetl/ai-meta/issues/189) [noetl/ai-meta#189](https://github.com/noetl/ai-meta/issues/189) [noetl/ai-meta#189](https://github.com/noetl/ai-meta/issues/189) [#190](https://github.com/noetl/cli/issues/190) [noetl/ai-meta#189](https://github.com/noetl/ai-meta/issues/189)

## [4.15.1](https://github.com/noetl/cli/compare/v4.15.0...v4.15.1) (2026-07-13)

### Bug Fixes

* **release:** bump noetl-executor to 0.6.0 so Tool::Provider publishes to crates.io ([#67](https://github.com/noetl/cli/issues/67)) ([287bbd1](https://github.com/noetl/cli/commit/287bbd162b28ef1c3590001d145b2253b24a5888)), closes [noetl/ai-meta#190](https://github.com/noetl/ai-meta/issues/190)

## [4.15.0](https://github.com/noetl/cli/compare/v4.14.0...v4.15.0) (2026-07-13)

### Features

* **provider:** local-mode passthrough for endpoint / stack / confirm (round 3) ([#65](https://github.com/noetl/cli/issues/65)) ([8436790](https://github.com/noetl/cli/commit/8436790c380a613bef6b4cb7b8920c712bde60bb)), closes [noetl/ai-meta#189](https://github.com/noetl/ai-meta/issues/189) [noetl/ai-meta#189](https://github.com/noetl/ai-meta/issues/189)

## [4.14.0](https://github.com/noetl/cli/compare/v4.13.0...v4.14.0) (2026-07-13)

### Features

* **provider:** dispatch kind: provider through the local CLI runtime + noetl-tools 3.22.0 ([#64](https://github.com/noetl/cli/issues/64)) ([75edc68](https://github.com/noetl/cli/commit/75edc68cc9bb5ceddb13be4f70b74766cea76f33)), closes [noetl/ai-meta#185](https://github.com/noetl/ai-meta/issues/185) [noetl/worker#183](https://github.com/noetl/worker/issues/183) [noetl/worker#183](https://github.com/noetl/worker/issues/183) [noetl/ai-meta#185](https://github.com/noetl/ai-meta/issues/185) [noetl/ai-meta#189](https://github.com/noetl/ai-meta/issues/189) [noetl/ai-meta#189](https://github.com/noetl/ai-meta/issues/189) [noetl/ai-meta#185](https://github.com/noetl/ai-meta/issues/185) [noetl/tools#87](https://github.com/noetl/tools/issues/87) [noetl/ai-meta#189](https://github.com/noetl/ai-meta/issues/189)

## [4.13.0](https://github.com/noetl/cli/compare/v4.12.0...v4.13.0) (2026-07-11)

### Features

* **ehdb:** `noetl ehdb query tier` raw data-plane tier console ([#178](https://github.com/noetl/cli/issues/178)) ([#62](https://github.com/noetl/cli/issues/62)) ([c168f42](https://github.com/noetl/cli/commit/c168f4266516e0ee4fe9f11df3b13e64b8da208c))

## [4.12.0](https://github.com/noetl/cli/compare/v4.11.0...v4.12.0) (2026-07-07)

### Features

* **ehdb:** noetl ehdb query — read-only CLI console for the EHDB Query Interface ([#61](https://github.com/noetl/cli/issues/61)) ([78c139b](https://github.com/noetl/cli/commit/78c139bad30cb65ed710d4a1641c323112ddb0ab)), closes [noetl/ai-meta#178](https://github.com/noetl/ai-meta/issues/178) [noetl/server#277](https://github.com/noetl/server/issues/277) [noetl/ai-meta#178](https://github.com/noetl/ai-meta/issues/178)

## [4.11.0](https://github.com/noetl/cli/compare/v4.10.0...v4.11.0) (2026-06-12)

### Features

* noetl subscribe — local-mode subscription listener (RFC [#90](https://github.com/noetl/cli/issues/90) Phase 6) ([a005e32](https://github.com/noetl/cli/commit/a005e32213b4ba6d1b0c6674eacc928f91802fe4)), closes [noetl/cli#59](https://github.com/noetl/cli/issues/59)

## [4.10.0](https://github.com/noetl/cli/compare/v4.9.0...v4.10.0) (2026-06-07)

### Features

* **executor:** propagate ToolResult.pending_callback (noetl-tools 2.21 compat) ([8eb0087](https://github.com/noetl/cli/commit/8eb00876e6ab5f41e2ea0346e8e84f32a28f5f1c)), closes [noetl/tools#37](https://github.com/noetl/tools/issues/37) [noetl/cli#55](https://github.com/noetl/cli/issues/55) [noetl/ai-meta#43](https://github.com/noetl/ai-meta/issues/43)

## [4.9.0](https://github.com/noetl/cli/compare/v4.8.0...v4.9.0) (2026-06-04)

### Features

* **events:** extract noetl-events workspace crate (EE-4 PR 1) ([a2d9cc1](https://github.com/noetl/cli/commit/a2d9cc105ba50a56d2486034937f94859a5f4a64)), closes [noetl/ai-meta#49](https://github.com/noetl/ai-meta/issues/49) [noetl/ai-meta#49](https://github.com/noetl/ai-meta/issues/49)

## [4.8.0](https://github.com/noetl/cli/compare/v4.7.0...v4.8.0) (2026-06-02)

### Features

* **executor:** replace gsutil shellout with object_store GCS helper ([d5f26ff](https://github.com/noetl/cli/commit/d5f26ff2b98c90332b426ab9a7ff7c6229c060cb)), closes [noetl/ai-meta#31](https://github.com/noetl/ai-meta/issues/31)

## [4.7.0](https://github.com/noetl/cli/compare/v4.6.0...v4.7.0) (2026-06-01)

### Features

* **arrow-flight-client:** mTLS client identity (R-2.3 Phase C2.4) ([ef1e867](https://github.com/noetl/cli/commit/ef1e867e1e6f53256e918e291a7a8bf66e72e065)), closes [noetl/noetl#648](https://github.com/noetl/noetl/issues/648) [noetl/noetl#648](https://github.com/noetl/noetl/issues/648) [noetl/ai-meta#33](https://github.com/noetl/ai-meta/issues/33)

## [4.6.0](https://github.com/noetl/cli/compare/v4.5.0...v4.6.0) (2026-06-01)

### Features

* **arrow-flight-client:** bearer-token auth on the client (R-2.3 Phase C2.3) ([95fbe97](https://github.com/noetl/cli/commit/95fbe979aa27e7c5c139e05aefb0f42bfa9e9e50)), closes [noetl/noetl#647](https://github.com/noetl/noetl/issues/647) [noetl/noetl#647](https://github.com/noetl/noetl/issues/647) [noetl/ai-meta#33](https://github.com/noetl/ai-meta/issues/33)

## [4.5.0](https://github.com/noetl/cli/compare/v4.4.0...v4.5.0) (2026-06-01)

### Features

* **arrow-flight-client:** TLS client config (R-2.3 Phase C2.2) ([7aa2c36](https://github.com/noetl/cli/commit/7aa2c36d5f0d55a5c7194d6e5981723178fbce7a)), closes [noetl/noetl#646](https://github.com/noetl/noetl/issues/646) [noetl/noetl#646](https://github.com/noetl/noetl/issues/646) [noetl/ai-meta#33](https://github.com/noetl/ai-meta/issues/33)

## [4.4.0](https://github.com/noetl/cli/compare/v4.3.0...v4.4.0) (2026-06-01)

### Features

* **arrow-flight-client:** get_flight_info discovery surface (R-2.3 Phase C1) ([0378e72](https://github.com/noetl/cli/commit/0378e72bc78155564f40b7be3876da975fcfca56)), closes [noetl/noetl#644](https://github.com/noetl/noetl/issues/644) [#41](https://github.com/noetl/cli/issues/41) [noetl/noetl#644](https://github.com/noetl/noetl/issues/644) [noetl/ai-meta#30](https://github.com/noetl/ai-meta/issues/30)

## [4.3.0](https://github.com/noetl/cli/compare/v4.2.0...v4.3.0) (2026-06-01)

### Features

* **arrow-flight-client:** noetl-arrow-flight-client crate (R-2.3 Phase B) ([4bf1891](https://github.com/noetl/cli/commit/4bf1891de32e0be96c9eb33f99a5360728cb2f9e)), closes [noetl/noetl#643](https://github.com/noetl/noetl/issues/643) [#643](https://github.com/noetl/cli/issues/643) [noetl/noetl#643](https://github.com/noetl/noetl/issues/643) [noetl/ai-meta#30](https://github.com/noetl/ai-meta/issues/30)

## [4.2.0](https://github.com/noetl/cli/compare/v4.1.0...v4.2.0) (2026-05-31)

### Features

* **workspace:** add noetl-arrow-cache crate (R-2.1) ([ca5559a](https://github.com/noetl/cli/commit/ca5559a4bf44d3efa0cdd595d64f5b7946d76377)), closes [noetl/ai-meta#30](https://github.com/noetl/ai-meta/issues/30)

## [4.1.0](https://github.com/noetl/cli/compare/v4.0.0...v4.1.0) (2026-05-31)

### Features

* **executor:** enrich ExecutorEvent with optional event_id / worker_id / meta (R-1.2 PR-EE-1, 0.3.1) ([83caadf](https://github.com/noetl/cli/commit/83caadf48a88be1b6d98772198bd545062d731dc)), closes [noetl/ai-meta#30](https://github.com/noetl/ai-meta/issues/30) [noetl/ai-meta#30](https://github.com/noetl/ai-meta/issues/30) [noetl/ai-meta#30](https://github.com/noetl/ai-meta/issues/30)

## [4.0.0](https://github.com/noetl/cli/compare/v3.1.0...v4.0.0) (2026-05-31)

### ⚠ BREAKING CHANGES

* **executor:** to the public trait + struct → 0.2.1 → **0.3.0**
(0.x semver convention: minor bump for breaking).  Bin's
`noetl-executor = { ..., version = "0.3" }` updated to match.

Safe to break: no production consumer imports this module today.
noetl-worker 1.1.2 (currently on crates.io) doesn't use the trait;
PR-2d-2 in the worker repo will be its first adoption against the
new 0.3.0 surface.

## Tests

8 new unit tests including a reusable `MockSource` implementation
that records ack/nack calls in an `Arc<Mutex<Vec<MockAck>>>` for
test assertions:

- `empty_source_returns_none`
- `next_yields_in_order_and_increments_handles`
- `ack_and_nack_recorded_in_order`
- `already_claimed_outcome_carries_handle`
- `retry_later_outcome_carries_error_message`
- `failed_outcome_carries_error_message`
- `command_round_trips_through_serde_with_defaults`
- `command_round_trips_through_serde_with_full_fields`

The `MockSource` itself is testability scaffold that worker tests
in PR-2d-2 can lift verbatim.

Workspace tests: 193 passing (99 noetl-executor unit + 12
integration + 41 noetl + 41 ntl).

## What's next (PR-2d-2 in noetl/worker)

After 0.3.0 publishes:

- Add `NatsCommandSource { subscriber, client, worker_id }` in
  repos/worker/src/nats/source.rs implementing the new trait.
- Translate at the seam between `crate::client::Command` and the
  enriched `noetl_executor::worker::source::Command`.
- Refactor `Worker::process_commands` to drive through
  `CommandSource::next` + `ack`/`nack` instead of the inline
  subscriber + client calls.
- Mock-source unit tests for the dispatcher.

### Features

* **executor:** redesign CommandSource trait with ack lifecycle + richer Command (R-1.2 PR-2d-1, bumps to 0.3.0) ([a673709](https://github.com/noetl/cli/commit/a67370922649b0c1b17e99cb57efd488942bd499)), closes [noetl/ai-meta#30](https://github.com/noetl/ai-meta/issues/30)

## [3.1.0](https://github.com/noetl/cli/compare/v3.0.0...v3.1.0) (2026-05-30)

### Features

* **executor:** add structured Condition + 12-variant Operator (R-1.2 PR-2b, bumps to 0.2.1) ([687f83c](https://github.com/noetl/cli/commit/687f83c153987d66f433b43b9d48fc28057f0a74)), closes [noetl/ai-meta#30](https://github.com/noetl/ai-meta/issues/30)

## [3.0.0](https://github.com/noetl/cli/compare/v2.24.0...v3.0.0) (2026-05-30)

### ⚠ BREAKING CHANGES

* **executor:** to the public types -> bump to 0.2.0 (0.x semver
treats minor bumps as breaking).  Bin's `Cargo.toml` updated to
`noetl-executor = { path = "executor", version = "0.2" }` so the
workspace builds against the local 0.2 source and `cargo publish`
resolves against the published 0.2 line.

## Verification

- `cargo build --workspace` clean.
- `cargo test --workspace`: 174 passing (no test changes needed
  except a single `"exec_test".into()` -> `12345i64` for the
  noop-sink test, which the type change forced).
- No behavior change in any of the existing 80 unit + 12
  integration noetl-executor tests.

## What this unblocks

- PR-2b (noetl/cli): extend `executor::condition` with structured
  Condition + 12-variant Operator; bump to 0.2.1.
- PR-2c (noetl/worker): replace `WorkerEvent` with `ExecutorEvent`
  directly -- no type conversion needed.
- PR-2d (noetl/worker): NATS subscriber implements
  `executor::worker::source::CommandSource` against worker's
  i64-typed snowflake ids -- no conversion needed.

### Miscellaneous Chores

* **executor:** align execution_id to i64 across the crate (R-1.2 PR-2a, bumps to 0.2.0) ([ee95ae7](https://github.com/noetl/cli/commit/ee95ae75437c1f8db3979a1f2fc30748953ac99d)), closes [noetl/ai-meta#30](https://github.com/noetl/ai-meta/issues/30)

## [2.24.0](https://github.com/noetl/cli/compare/v2.23.0...v2.24.0) (2026-05-30)

### Features

* **executor:** extract Tool::Auth + Tool::Sink helpers via bridge (R-1.1 PR-2c-8) ([a58202c](https://github.com/noetl/cli/commit/a58202c2e83639a68c4d3914b856bcb32b9a8ec5)), closes [noetl/ai-meta#30](https://github.com/noetl/ai-meta/issues/30) [noetl/cli#19](https://github.com/noetl/cli/issues/19)

## [2.23.0](https://github.com/noetl/cli/compare/v2.22.0...v2.23.0) (2026-05-30)

### Features

* **executor:** codify § H.10 finding for Tool::Playbook (R-1.1 PR-2c-7) ([7a4c486](https://github.com/noetl/cli/commit/7a4c486615d3036710cf64fb8fad386238ac320f)), closes [noetl/ai-meta#30](https://github.com/noetl/ai-meta/issues/30) [noetl/cli#19](https://github.com/noetl/cli/issues/19)

## [2.22.0](https://github.com/noetl/cli/compare/v2.21.0...v2.22.0) (2026-05-30)

### Features

* **executor:** wire Tool::DuckDb through noetl-tools bridge (R-1.1 PR-2c-6) ([b5d1111](https://github.com/noetl/cli/commit/b5d1111647650aa73703787833ea050fa781b562)), closes [noetl/ai-meta#30](https://github.com/noetl/ai-meta/issues/30) [noetl/cli#19](https://github.com/noetl/cli/issues/19)

## [2.21.0](https://github.com/noetl/cli/compare/v2.20.0...v2.21.0) (2026-05-30)

### Features

* **executor:** wire Tool::Http through noetl-tools bridge (R-1.1 PR-2c-5) ([d504f71](https://github.com/noetl/cli/commit/d504f7190b65138e3955b41d7462edffe1b6fbbe)), closes [noetl/ai-meta#36](https://github.com/noetl/ai-meta/issues/36) [noetl/cli#19](https://github.com/noetl/cli/issues/19)

## [2.20.0](https://github.com/noetl/cli/compare/v2.19.0...v2.20.0) (2026-05-30)

### Features

* **executor:** wire Tool::Shell through noetl-tools bridge (R-1.1 PR-2c-4) ([9c747e1](https://github.com/noetl/cli/commit/9c747e1358616126d2ac894dd630810216c907f4))

## [2.19.0](https://github.com/noetl/cli/compare/v2.18.0...v2.19.0) (2026-05-30)

### Features

* **executor:** wire Tool::Rhai through noetl-tools bridge (R-1.1 PR-2c-3) ([fe07488](https://github.com/noetl/cli/commit/fe074880c29330baf43ac007b1a1b02626006500))

## [2.18.0](https://github.com/noetl/cli/compare/v2.17.1...v2.18.0) (2026-05-30)

### Features

* **executor:** flesh out tools_bridge adapters (R-1.1 PR-2c-2) ([7750cf2](https://github.com/noetl/cli/commit/7750cf23ef4cc084e237ae5093c2683869569127))

## [2.17.1](https://github.com/noetl/cli/compare/v2.17.0...v2.17.1) (2026-05-29)

### Bug Fixes

* **auth:** include region segment in Auth0 dashboard URL for regional tenants ([7330815](https://github.com/noetl/cli/commit/733081583371622817917dc4397b85a44b33f2bc)), closes [noetl/ai-meta#18](https://github.com/noetl/ai-meta/issues/18) [noetl/ai-meta#18](https://github.com/noetl/ai-meta/issues/18)

## [2.17.0](https://github.com/noetl/cli/compare/v2.16.0...v2.17.0) (2026-05-28)

### Features

* **cli:** port-forward port-conflict probe + global --context flag ([afe03e9](https://github.com/noetl/cli/commit/afe03e9d86e38743235a5a38a8e035a1ea8675c9))

## [2.16.0](https://github.com/noetl/cli/compare/v2.15.0...v2.16.0) (2026-05-28)

### Features

* **cli:** noetl context init --from-gateway ([16b46e5](https://github.com/noetl/cli/commit/16b46e576dd80bd8a6b754b1578cae32dc4fc9b8)), closes [#16](https://github.com/noetl/cli/issues/16) [#13](https://github.com/noetl/cli/issues/13) [#14](https://github.com/noetl/cli/issues/14) [#16](https://github.com/noetl/cli/issues/16) [#124](https://github.com/noetl/cli/issues/124)

## [2.15.0](https://github.com/noetl/cli/compare/v2.14.3...v2.15.0) (2026-05-28)

### Features

* **cli:** context update + gateway 401 + PKCE callback URL hints ([e64b127](https://github.com/noetl/cli/commit/e64b12721048695241790fb2e353dfcfe5d786a5))
* **cli:** noetl context port-forward — managed kubectl tunnel ([1e7f69a](https://github.com/noetl/cli/commit/1e7f69ac3583e66fa7930f5a4544b79349ccf4ac)), closes [#13](https://github.com/noetl/cli/issues/13) [#13](https://github.com/noetl/cli/issues/13) [#13](https://github.com/noetl/cli/issues/13)

## [2.14.3](https://github.com/noetl/cli/compare/v2.14.2...v2.14.3) (2026-05-18)

### Bug Fixes

* **exec:** normalize distributed workload overrides ([22065cc](https://github.com/noetl/cli/commit/22065cc251733798d3f0ab303c6df4f6b09c76c1))

## [2.14.2](https://github.com/noetl/cli/compare/v2.14.1...v2.14.2) (2026-05-15)

### Bug Fixes

* publish cli release assets after semantic release ([d708e74](https://github.com/noetl/cli/commit/d708e747e08f0654445343b3a032a3175f06ed3d))
* skip optional package publishers without usable tokens ([8897369](https://github.com/noetl/cli/commit/889736920c2cba821efc75cef6eb30960d07625c))

## [2.14.1](https://github.com/noetl/cli/compare/v2.14.0...v2.14.1) (2026-05-05)

### Bug Fixes

* **cli:** capture kind:shell stdout into step_results ([86d9a93](https://github.com/noetl/cli/commit/86d9a939486f9edfab36f75c840f83e76fa8db5b)), closes [cli#8](https://github.com/noetl/cli/issues/8)

## [2.14.0](https://github.com/noetl/cli/compare/v2.13.0...v2.14.0) (2026-05-05)

### Features

* **cli:** --json on local runtime emits RunOutcome envelope ([f528781](https://github.com/noetl/cli/commit/f528781ab12ddc76ad0f246583548af05db25474))

## [2.13.0](https://github.com/noetl/cli/compare/v2.12.1...v2.13.0) (2026-03-30)

### Features

* **dsl:** add DSL v2 input field support for playbook composition ([fd4c3ee](https://github.com/noetl/cli/commit/fd4c3ee2d2f07270b97df97f50ae1c0c9aacd146))

## [2.12.1](https://github.com/noetl/cli/compare/v2.12.0...v2.12.1) (2026-03-28)

### Bug Fixes

* **docker:** build and package noetl binary with clean context ([92ab3e7](https://github.com/noetl/cli/commit/92ab3e7cba6b05c1f76ad97677ccbeecd25bbe07))
* **publish:** bump 2.12.1 and fix ai args borrow ([6fbf440](https://github.com/noetl/cli/commit/6fbf4409038ea7d832f0c0499dad8927fa1e6c5e))

## [2.12.0](https://github.com/noetl/cli/compare/v2.11.0...v2.12.0) (2026-03-27)

### Features

* **cli:** add codex passthrough, doctor check, and ai scaffold command ([1bf127e](https://github.com/noetl/cli/commit/1bf127eb60b71658d2bc9c9a947209213808e048))

## [2.11.0](https://github.com/noetl/cli/compare/v2.10.0...v2.11.0) (2026-03-20)

### Features

* add localhost PKCE browser login flow ([b49e9cf](https://github.com/noetl/cli/commit/b49e9cfc00cc8f71455fc74e7f025be0f56f9cf3))

## [2.10.0](https://github.com/noetl/cli/compare/v2.9.0...v2.10.0) (2026-03-20)

### Features

* add browser device auth flow and optional auth0 secret ([3ef88b3](https://github.com/noetl/cli/commit/3ef88b39692ab271dc639b7ba7c1d14ec8b8ecfc))

## [2.9.0](https://github.com/noetl/cli/compare/v2.8.8...v2.9.0) (2026-03-19)

### Features

* add console REPL and preserve context auth state on updates ([6eb8840](https://github.com/noetl/cli/commit/6eb88407af4975e992d515cc18fd3de1b2d928d4))

## [2.8.8](https://github.com/noetl/cli/compare/v2.8.7...v2.8.8) (2026-03-17)

### Bug Fixes

* add execute rerun command and canonical payload contract ([a2f4ca5](https://github.com/noetl/cli/commit/a2f4ca5e9114145871fb52ed7ce463a676409fb6))

## 2.8.7 (2026-03-02)

### Bug Fixes

* make release input parsing event-safe ([6cca33f](https://github.com/noetl/cli/commit/6cca33f938cd49006f492e67cbd6d145b2acd9e8))
* release workflows on push and semantic auth ([593ca30](https://github.com/noetl/cli/commit/593ca30a2085e735c373f7ca5fc6bc25a45d28d5))
* remove secret expressions from workflow conditions ([f5317de](https://github.com/noetl/cli/commit/f5317de29b936ddcd56b90cf4f087f8f5698165e))
