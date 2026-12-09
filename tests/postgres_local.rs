//! `kind: postgres` on the local runtime (noetl/cli#145): `noetl dsl
//! validate` accepts it locally, strict mode keeps its other checks, and the
//! shipped example is valid on both runtimes.  No database needed; the live
//! test is `tests/postgres_live.rs`.

use noetl::dsl::validate::{validate_str_at, Runtime};
use std::path::Path;

const HEAD: &str = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: pg\n  path: tests/pg\n";

/// The step from the issue, in a full envelope.
fn issue_playbook(extra_tool_keys: &str) -> String {
    format!(
        r#"{HEAD}workload:
  tenant_id: "u"
  event_type: "e"
  source_code: "c"
workflow:
  - step: start
    tool: {{ kind: noop }}
    next: [ {{ step: fetch }} ]
  - step: fetch
    tool: {{ kind: noop, result: {{ body: '{{"data": []}}' }} }}
    next: [ {{ step: load }} ]
  - step: load
    tool:
      kind: postgres
      auth: app_db            # local credential alias
{extra_tool_keys}      query: |
        INSERT INTO records (tenant_id, subject_id, record_id, raw_data, event_type, source_code)
        SELECT $1, (e->>'subjectId')::int, (e->>'recordId')::int, e, $2, $3
        FROM jsonb_array_elements($4::jsonb -> 'data') AS e
        ON CONFLICT (content_hash) DO NOTHING
      params: ["{{{{ tenant_id }}}}", "{{{{ event_type }}}}", "{{{{ source_code }}}}", "{{{{ fetch.body }}}}"]
"#
    )
}

fn validate(text: &str, runtime: Runtime, strict: bool) -> (Vec<String>, Vec<String>) {
    let (errors, warnings) = validate_str_at(Path::new("pg.yaml"), text, runtime, strict);
    (errors, warnings.iter().map(|w| w.to_string()).collect())
}

#[test]
fn the_issue_playbook_is_valid_locally_and_on_the_server() {
    let text = issue_playbook("");
    for runtime in [Runtime::Local, Runtime::Distributed] {
        let (errors, warnings) = validate(&text, runtime, true);
        assert!(errors.is_empty(), "{runtime:?}: {errors:?}");
        assert!(warnings.is_empty(), "{runtime:?}: {warnings:?}");
    }
}

#[test]
fn every_postgres_key_is_read_locally() {
    let keys =
        "      credential: other\n      connection_string: \"host=h\"\n      host: h\n      port: \"5432\"\n      \
                database: d\n      user: u\n      password: p\n      schema: public\n      as_objects: false\n      \
                retry: { max_attempts: 2 }\n";
    let (errors, warnings) = validate(&issue_playbook(keys), Runtime::Local, true);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn strict_mode_still_refuses_other_problems() {
    // A misspelt key is a local_runtime warning, an error under --strict.
    let text = issue_playbook("      qeury_timeout: 5\n");
    let (errors, warnings) = validate(&text, Runtime::Local, false);
    assert!(errors.is_empty(), "{errors:?}");
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("tool.qeury_timeout") && w.contains("kind: postgres")),
        "{warnings:?}"
    );
    let (errors, _) = validate(&text, Runtime::Local, true);
    assert!(errors.iter().any(|e| e.contains("strict mode refuses")), "{errors:?}");

    // A step without `start` is still a deprecation finding under --strict.
    let no_start = issue_playbook("").replace("step: start", "step: begin");
    let (errors, _) = validate(&no_start, Runtime::Local, true);
    assert!(errors.iter().any(|e| e.contains("strict mode refuses")), "{errors:?}");

    // An `auth:` block is not a postgres credential alias (the worker reads a
    // string): refused at load, not silently ignored.
    let block = issue_playbook("").replace("auth: app_db ", "auth: { credential: app_db } ");
    let (errors, _) = validate(&block, Runtime::Local, false);
    assert!(
        errors
            .iter()
            .any(|e| e.contains("step 'load'") && e.contains("is a credential alias string")),
        "{errors:?}"
    );
}

#[test]
fn a_server_only_kind_is_still_refused_with_postgres_in_the_list() {
    let text = format!("{HEAD}workflow:\n  - step: start\n    tool: {{ kind: snowflake, query: 'select 1' }}\n");
    let (errors, _) = validate(&text, Runtime::Local, false);
    let msg = errors.join("\n");
    assert!(msg.contains("step `start`: kind `snowflake`"), "{msg}");
    assert!(
        msg.contains("Local tool kinds: shell, http, playbook, duckdb, postgres,"),
        "{msg}"
    );
}

#[test]
fn the_shipped_example_is_valid_on_both_runtimes() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/postgres/pg_local.yaml");
    let text = std::fs::read_to_string(&path).unwrap();
    for runtime in [Runtime::Local, Runtime::Distributed] {
        let (errors, warnings) = validate_str_at(&path, &text, runtime, true);
        assert!(errors.is_empty(), "{runtime:?}: {errors:?}");
        assert!(warnings.is_empty(), "{runtime:?}: {warnings:?}");
    }
}
