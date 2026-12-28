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
        "duckdb" => &["db_path"],
        "wasm" => &["args"],
        "python" => &["input"],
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
            // CLI-only kinds (provider / auth / sink / object_store) have
            // their own lists.
            assert!(
                ["provider", "auth", "sink", "object_store", "unsupported"].contains(&kind),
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
    assert_eq!(
        checked, 12,
        "shell, http, playbook, duckdb, postgres, rhai, python, agent, mcp, noop, subscription, wasm"
    );
}

/// `noetl::dsl::python_script_keys` stays equal to the executor's
/// `PythonScript` / `PythonScriptSource` models (noetl-tools' `script:` and
/// `script.source:` blocks), so a `kind: python` key is never reported as
/// ignored while the runtime reads it.
#[test]
fn python_script_key_lists_match_the_executor_models() {
    let keys = |schema: schemars::Schema| -> BTreeSet<String> {
        let schema = serde_json::to_value(schema).unwrap();
        schema["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("no properties: {schema:#}"))
            .keys()
            .cloned()
            .collect()
    };
    let listed = |block: &str| -> BTreeSet<String> {
        let list = noetl::dsl::python_script_keys(block).unwrap();
        list.iter().map(|k| k.to_string()).collect()
    };
    let script = keys(schemars::schema_for!(noetl_executor::playbook::PythonScript));
    assert_eq!(listed("script"), script, "script");
    let source = keys(schemars::schema_for!(noetl_executor::playbook::PythonScriptSource));
    assert_eq!(listed("source"), source, "script.source");
    assert!(noetl::dsl::python_script_keys("other").is_none());
}

/// Review r7 #4: `noetl::dsl::local_auth_keys` stays equal to the structs the
/// `auth:` maps are decoded into: the executor's `AuthConfig` for `http`
/// (plus its serde aliases), the noetl-tools `AuthConfig` for the others.
#[test]
fn auth_key_lists_match_the_auth_models() {
    let schema = serde_json::to_value(schemars::schema_for!(noetl_executor::playbook::AuthConfig)).unwrap();
    let mut want: BTreeSet<String> = schema["properties"]
        .as_object()
        .unwrap_or_else(|| panic!("AuthConfig schema has no properties: {schema:#}"))
        .keys()
        .cloned()
        .collect();
    want.extend(["source", "type"].map(String::from));
    let got: BTreeSet<String> = noetl::dsl::local_auth_keys("http")
        .unwrap()
        .iter()
        .map(|k| k.to_string())
        .collect();
    assert_eq!(got, want, "http");

    let full = noetl_tools::registry::AuthConfig {
        auth_type: Default::default(),
        credential: Some(String::new()),
        token: Some(String::new()),
        username: Some(String::new()),
        password: Some(String::new()),
        header: Some(String::new()),
        scopes: Some(Vec::new()),
    };
    let want: BTreeSet<String> = serde_json::to_value(full)
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    for kind in ["agent", "mcp", "provider"] {
        let got: BTreeSet<String> = noetl::dsl::local_auth_keys(kind)
            .unwrap()
            .iter()
            .map(|k| k.to_string())
            .collect();
        assert_eq!(got, want, "{kind}");
    }
    assert_eq!(
        noetl::dsl::local_auth_keys("object_store").unwrap(),
        noetl_tools::tools::object_store::AUTH_KEYS
    );
}
