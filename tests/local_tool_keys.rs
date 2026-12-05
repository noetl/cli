//! Review r2 (finding 3): the local runtime reports keys of a shared tool
//! kind that its decode would silently drop.  `noetl::dsl::local_tool_keys`
//! lists, per kind, the keys the local `Tool` model reads; this test keeps
//! those lists equal to the executor's `Tool` schema (plus serde aliases,
//! which a schema does not carry), so a new field cannot be reported as
//! "ignored" and a removed one cannot go silent.

use std::collections::BTreeSet;

/// serde aliases of `noetl_executor::playbook::Tool` fields, per kind.
fn aliases(kind: &str) -> &'static [&'static str] {
    match kind {
        "mcp" => &["url", "name", "action", "tool_name", "args"],
        _ => &[],
    }
}

#[test]
fn shared_tool_key_lists_match_the_executor_tool_model() {
    let schema = serde_json::to_value(schemars::schema_for!(noetl_executor::playbook::Tool)).unwrap();
    let variants = schema["oneOf"]
        .as_array()
        .or_else(|| schema["anyOf"].as_array())
        .unwrap_or_else(|| panic!("Tool schema has no oneOf: {schema:#}"));
    let mut checked = 0;
    for v in variants {
        let Some(props) = v["properties"].as_object() else {
            continue;
        };
        let kind = props["kind"]["const"]
            .as_str()
            .or_else(|| props["kind"]["enum"][0].as_str())
            .unwrap_or_else(|| panic!("variant without a kind tag: {v:#}"));
        let Some(listed) = noetl::dsl::local_tool_keys(kind) else {
            // CLI-only kinds (provider / auth / sink) have their own lists.
            assert!(
                ["provider", "auth", "sink", "unsupported"].contains(&kind),
                "kind `{kind}` has a local model but no key list in noetl::dsl::local_tool_keys"
            );
            continue;
        };
        let mut want: BTreeSet<&str> = props.keys().map(String::as_str).filter(|k| *k != "kind").collect();
        want.extend(aliases(kind));
        let got: BTreeSet<&str> = listed.iter().copied().collect();
        assert_eq!(
            got, want,
            "local_tool_keys(\"{kind}\") != the executor Tool::{kind} fields"
        );
        checked += 1;
    }
    assert_eq!(checked, 7, "shell, http, playbook, duckdb, rhai, agent, mcp");
}
