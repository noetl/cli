# noetl/e2e fixtures that use templated numeric loop / frame fields

Byte-for-byte copies from `noetl/e2e` (commit 9cc5dda7b3ea55dba4135b1248377602476e875f), the source of truth:

- `fixtures/playbooks/batch_execution/frame_heartbeat_regression/frame_heartbeat_regression.yaml` (`frame.lease_seconds: "{{ frame_lease_seconds }}"`)
- `fixtures/playbooks/load_test/state_report_synthetic_load/state_report_synthetic_load.yaml` (`max_in_flight: '{{ ... }}'`)

They were rejected by `noetl-orchestrate-core` <= 0.2.x ("invalid type: string, expected u32/u64") and parse since 0.3.0 (noetl/server#617, #628).
`tests/core_templated_numerics.rs` loads both. Do not edit them here; refresh from noetl/e2e instead.
