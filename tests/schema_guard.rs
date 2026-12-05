//! Guards for the playbook JSON Schema (noetl/ai-meta#201, plan issue #6).
//!
//! Since plan issue #6 the schema is not derived from a CLI-side model any
//! more: `noetl schema` prints the shared core crate's schema
//! (`noetl_orchestrate_core::dsl::playbook_schema`), the same grammar the
//! server validates against. These tests keep the committed artifact equal to
//! it, so the CLI's published schema cannot drift from the server's grammar.

use std::path::PathBuf;

use noetl_orchestrate_core::playbook::ToolKindGates;

fn committed() -> serde_json::Value {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("schema/playbook.schema.json");
    let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()));
    serde_json::from_str(&text).expect("committed schema is valid JSON")
}

/// The committed artifact must equal the crate's schema.
///
/// If this fails the core crate changed (a new rev / version) and the schema
/// was not regenerated:
///     cargo run --bin noetl -- schema --output schema/playbook.schema.json
#[test]
fn committed_schema_is_the_core_crates_schema() {
    let core = noetl_orchestrate_core::dsl::playbook_schema(ToolKindGates::ALL_ON);
    assert_eq!(
        committed(),
        core,
        "schema/playbook.schema.json differs from noetl-orchestrate-core's schema. Run:\n    \
         cargo run --bin noetl -- schema --output schema/playbook.schema.json"
    );
    assert_eq!(
        noetl::dsl::playbook_schema(),
        core,
        "`noetl schema` prints the core schema"
    );
}

#[test]
fn schema_id_is_the_v2_url() {
    let s = committed();
    assert_eq!(s["$id"], "https://noetl.ai/schema/v2/playbook.schema.json");
    assert_eq!(s["$id"], noetl_orchestrate_core::dsl::SCHEMA_ID);
    assert_eq!(
        s["$schema"], "https://json-schema.org/draft/2020-12/schema",
        "draft must stay 2020-12: editors and the previous schema assume it"
    );
}

#[test]
fn schema_has_the_playbook_contract() {
    let s = committed();
    assert_eq!(s["type"], "object");
    let mut required: Vec<&str> = s["required"]
        .as_array()
        .expect("required is an array")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    required.sort();
    assert_eq!(required, vec!["apiVersion", "kind", "metadata", "workflow"]);

    let step_required: Vec<&str> = s["$defs"]["Step"]["required"]
        .as_array()
        .expect("Step.required")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        step_required.contains(&"step") && step_required.contains(&"tool"),
        "{step_required:?}"
    );

    // The local runtime runs `mcp` and `agent`, so the CLI's schema has the
    // gated kinds open.
    let kinds = serde_json::to_string(&s["$defs"]["ToolKind"]).unwrap();
    for k in ["\"mcp\"", "\"agent\"", "\"shell\"", "\"noop\""] {
        assert!(kinds.contains(k), "ToolKind must list {k}: {kinds}");
    }
}

/// A top-level `$schema:` is a known key in the core (0.2.1): any value is
/// accepted with no unknown-key warning, locally and on the server. The CLI
/// has no special case for it.
#[test]
fn a_schema_reference_is_accepted() {
    for url in [
        "https://noetl.ai/schema/v2/playbook.schema.json",
        "https://noetl.io/schema/playbook.schema.json",
        "./my-local-copy.schema.json",
    ] {
        let doc = format!(
            "$schema: {url}\napiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{name: t}}\nworkflow:\n  - step: start\n    tool: {{kind: noop}}\n"
        );
        let pb = noetl::dsl::load_local(&doc).unwrap_or_else(|e| panic!("{url}: {e}"));
        assert!(pb.warnings.is_empty(), "{url}: {:?}", pb.warnings);
        let (errors, warnings) =
            noetl::dsl::validate::validate_str(&doc, noetl::dsl::validate::Runtime::Distributed, true);
        assert!(
            errors.is_empty() && warnings.is_empty(),
            "{url}: {errors:?} {warnings:?}"
        );
    }
}

/// `$schema` is known only at the top level: on a step it is an unknown key,
/// reported by the core, the same locally and on the server.
#[test]
fn a_nested_schema_key_is_an_unknown_key() {
    let doc = "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {name: t}\nworkflow:\n  - step: start\n    $schema: x\n    tool: {kind: noop}\n";
    let pb = noetl::dsl::load_local(doc).expect("loads");
    let paths: Vec<&str> = pb.warnings.iter().map(|w| w.path.as_str()).collect();
    assert_eq!(paths, vec!["workflow[0].$schema"], "{:?}", pb.warnings);
    let (errors, warnings) = noetl::dsl::validate::validate_str(doc, noetl::dsl::validate::Runtime::Distributed, false);
    assert!(errors.is_empty(), "{errors:?}");
    let paths: Vec<&str> = warnings.iter().map(|w| w.path.as_str()).collect();
    assert_eq!(paths, vec!["workflow[0].$schema"], "{warnings:?}");
}
