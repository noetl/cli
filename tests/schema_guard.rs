//! Guards for the generated playbook JSON Schema (noetl/ai-meta#201).
//!
//! A schema nothing checks against is the dead-code trap in another costume: it
//! keeps being published, keeps looking authoritative, and silently stops
//! describing the model it was generated from. These tests are the forcing
//! function.

use std::path::PathBuf;

fn committed() -> serde_json::Value {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("schema/playbook.schema.json");
    let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()));
    serde_json::from_str(&text).expect("committed schema is valid JSON")
}

/// The committed artifact must equal what the model generates right now.
///
/// If this fails the model changed and the schema was not regenerated:
///     cargo run -- schema --output schema/playbook.schema.json
#[test]
fn committed_schema_is_not_stale() {
    let generated = noetl_executor::playbook::playbook_json_schema();
    assert_eq!(
        committed(),
        generated,
        "schema/playbook.schema.json is STALE — the playbook model changed \
         without regenerating it. Run:\n    \
         cargo run -- schema --output schema/playbook.schema.json"
    );
}

/// Shape contract with the schema this replaces (the retired Python
/// `_generate_schema` output).
#[test]
fn schema_matches_the_reference_shape() {
    let s = committed();
    assert_eq!(
        s["$schema"], "https://json-schema.org/draft/2020-12/schema",
        "draft must stay 2020-12 — editors and the reference schema assume it"
    );
    assert_eq!(s["type"], "object");

    let mut required: Vec<&str> = s["required"]
        .as_array()
        .expect("required is an array")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    required.sort();
    assert_eq!(
        required,
        vec!["apiVersion", "kind", "metadata", "workflow"],
        "the required set is a compatibility contract with the previous schema"
    );

    let mut props: Vec<&str> = s["properties"]
        .as_object()
        .expect("properties is an object")
        .keys()
        .map(|k| k.as_str())
        .collect();
    props.sort();
    assert_eq!(
        props,
        vec![
            "apiVersion",
            "executor",
            "keychain",
            "kind",
            "metadata",
            "workbook",
            "workflow",
            "workload"
        ],
        "root property set must match the reference schema"
    );

    assert!(
        s.get("additionalProperties").is_none(),
        "the schema must stay PERMISSIVE: the parser ignores unknown keys, so a \
         schema that rejected them would fail playbooks that run fine"
    );
}

/// The schema must actually constrain. A guard never shown to fail is
/// indistinguishable from a guard that cannot fail.
#[test]
fn schema_constrains_rather_than_rubber_stamps() {
    let s = committed();
    let defs = &s["$defs"];

    for (ty, key) in [("ToolSpec", "kind"), ("Step", "step"), ("LoopConfig", "iterator")] {
        assert!(
            defs[ty]["required"]
                .as_array()
                .map(|a| a.iter().any(|v| v == key))
                .unwrap_or(false),
            "{ty} must require `{key}`, or that part of a playbook is unconstrained"
        );
    }
    assert_eq!(
        defs["CursorSpec"]["required"].as_array().map(|a| a.len()),
        Some(3),
        "CursorSpec must require kind/auth/claim"
    );

    let lm = &defs["LoopMode"];
    assert!(
        lm.get("oneOf").is_some() || lm.get("enum").is_some(),
        "LoopMode must be a closed enumeration, or `mode: sideways` would validate"
    );
}

/// A case `then:` is a list of routes or a `{next: ...}` map, nothing else.
/// The old schema had an unconstrained first branch, so `then: done` (a scalar)
/// validated, matching what the parser used to accept and then ignore.
#[test]
fn case_then_admits_only_a_list_or_a_next_map() {
    let s = committed();
    let defs = &s["$defs"];
    let branches = defs["ThenBlock"]["anyOf"].as_array().expect("ThenBlock is an anyOf");
    assert_eq!(branches.len(), 2, "ThenBlock: {}", defs["ThenBlock"]);

    // Every branch is typed: none admits a string, number, bool or null.
    assert_eq!(branches[0]["type"], "array", "the list form comes first");
    assert_eq!(branches[0]["items"]["$ref"], "#/$defs/CaseRoute");
    assert_eq!(branches[1]["$ref"], "#/$defs/SingleThen");
    for b in branches {
        assert!(
            b.get("type").is_some() || b.get("$ref").is_some(),
            "an untyped ThenBlock branch admits a scalar `then:`: {b}"
        );
    }

    let single = &defs["SingleThen"];
    assert_eq!(single["type"], "object", "a scalar must not match the map form");
    assert_eq!(single["required"], serde_json::json!(["next"]));
    let mut props: Vec<&str> = single["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    props.sort();
    assert_eq!(props, vec!["next", "pipe"]);
    // Review r4: every local load refuses `pipe` (`pipe: ~` included), so the
    // schema must not offer it: `false` rejects any value.
    assert_eq!(single["properties"]["pipe"], false, "SingleThen.pipe must be `false`");
}

// --------------------------------------------------------------------------
// Real validation: documents through a JSON Schema validator (review r4).
// Structural assertions above can pass for the wrong reason; these check
// what an editor or CI linter using the published schema will actually say.
// --------------------------------------------------------------------------

fn validator() -> jsonschema::Validator {
    jsonschema::draft202012::new(&committed()).expect("committed schema compiles")
}

/// A minimal playbook whose step `route` has one case with `then`, plus the
/// steps `done` and `other` for the routes to target.
fn playbook_with_case(case: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "noetl.io/v2",
        "kind": "Playbook",
        "metadata": {"name": "schema_fixture"},
        "workflow": [
            {"step": "route", "case": [case]},
            {"step": "done"},
            {"step": "other"}
        ]
    })
}

#[test]
fn accepted_case_forms_validate() {
    let v = validator();
    let accepted = [
        (
            "then-list",
            serde_json::json!({"when": "{{ true }}", "then": [{"step": "done"}]}),
        ),
        (
            "then-list-when-args",
            serde_json::json!({"when": "{{ true }}", "then": [
                {"step": "other", "when": "{{ false }}"},
                {"step": "done", "args": {"k": "v"}}
            ]}),
        ),
        (
            "then-next-list",
            serde_json::json!({"when": "{{ true }}", "then": {"next": [{"step": "done"}]}}),
        ),
        (
            "then-next-one",
            serde_json::json!({"when": "{{ true }}", "then": {"next": {"step": "done"}}}),
        ),
        (
            "nested-conditional",
            serde_json::json!({"when": "{{ true }}", "then": [
                {"when": "{{ true }}", "then": [{"step": "done"}]}
            ]}),
        ),
        (
            "nested-next",
            serde_json::json!({"when": "{{ true }}", "then": [{"next": [{"step": "done"}]}]}),
        ),
        (
            "rhai-with-else",
            serde_json::json!({"rhai": "true", "then": [{"step": "done"}], "else": [{"step": "other"}]}),
        ),
        (
            "when_rhai-alias",
            serde_json::json!({"when_rhai": "true", "then": [{"step": "done"}]}),
        ),
        (
            "else-null",
            serde_json::json!({"when": "{{ true }}", "then": [{"step": "done"}], "else": null}),
        ),
        // Unknown keys stay open (dialect warnings, errors only under --strict).
        (
            "unknown-key-on-route",
            serde_json::json!({"when": "{{ true }}", "then": [{"step": "done", "whne": "x"}]}),
        ),
        // Review r5: the higher-priority key wins; the lower one is ignored
        // by the parser (and warned about), so these still validate.
        (
            "step-route-with-ignored-next",
            serde_json::json!({"when": "{{ true }}", "then": [{"step": "done", "next": "anything"}]}),
        ),
        (
            "conditional-route-with-ignored-next",
            serde_json::json!({"when": "{{ true }}", "then": [
                {"when": "x", "then": [{"step": "done"}], "next": 1}
            ]}),
        ),
        (
            "unknown-key-on-next-route",
            serde_json::json!({"when": "{{ true }}", "then": [{"next": [{"step": "done"}], "nxet": 1}]}),
        ),
    ];
    for (name, case) in accepted {
        let doc = playbook_with_case(case);
        let errors: Vec<String> = v
            .iter_errors(&doc)
            .map(|e| format!("{e} at {}", e.instance_path))
            .collect();
        assert!(errors.is_empty(), "{name} must validate: {errors:#?}\n{doc}");
    }
}

#[test]
fn rejected_case_forms_do_not_validate() {
    let v = validator();
    let rejected = [
        ("scalar-then", serde_json::json!({"when": "{{ true }}", "then": "done"})),
        ("null-then", serde_json::json!({"when": "{{ true }}", "then": null})),
        ("missing-then", serde_json::json!({"when": "{{ true }}"})),
        ("empty-then-list", serde_json::json!({"when": "{{ true }}", "then": []})),
        (
            "empty-next",
            serde_json::json!({"when": "{{ true }}", "then": {"next": []}}),
        ),
        (
            "missing-next",
            serde_json::json!({"when": "{{ true }}", "then": {"nxt": [{"step": "done"}]}}),
        ),
        (
            "bare-name-next",
            serde_json::json!({"when": "{{ true }}", "then": {"next": "done"}}),
        ),
        (
            "pipe",
            serde_json::json!({"when": "{{ true }}", "then": {"next": {"step": "done"}, "pipe": {"kind": "x"}}}),
        ),
        (
            "pipe-null",
            serde_json::json!({"when": "{{ true }}", "then": {"next": {"step": "done"}, "pipe": null}}),
        ),
        (
            "pipe-scalar",
            serde_json::json!({"when": "{{ true }}", "then": {"next": [{"step": "done"}], "pipe": "x"}}),
        ),
        (
            "route-without-key",
            serde_json::json!({"when": "{{ true }}", "then": [{"bogus": 1}]}),
        ),
        (
            "route-bare-name",
            serde_json::json!({"when": "{{ true }}", "then": ["done"]}),
        ),
        (
            "conditional-route-without-when",
            serde_json::json!({"when": "{{ true }}", "then": [{"then": [{"step": "done"}]}]}),
        ),
        (
            "nested-empty-then",
            serde_json::json!({"when": "{{ true }}", "then": [{"when": "x", "then": []}]}),
        ),
        (
            "empty-else",
            serde_json::json!({"when": "{{ true }}", "then": [{"step": "done"}], "else": []}),
        ),
        (
            "two-conditions",
            serde_json::json!({"when": "{{ true }}", "rhai": "true", "then": [{"step": "done"}]}),
        ),
        ("no-condition", serde_json::json!({"then": [{"step": "done"}]})),
        (
            "args-not-a-map",
            serde_json::json!({"when": "{{ true }}", "then": [{"step": "done", "args": [1]}]}),
        ),
        // Review r5: routes dispatch by key presence like the parser (`step`,
        // then `then`, then `next`); a valid lower-priority key beside an
        // invalid higher-priority one must not rescue the route.
        (
            "mixed-invalid-step-valid-next",
            serde_json::json!({"when": "{{ true }}", "then": [{"step": 1, "next": [{"step": "done"}]}]}),
        ),
        (
            "mixed-invalid-args-valid-next",
            serde_json::json!({"when": "{{ true }}", "then": [
                {"step": "done", "args": [1], "next": [{"step": "done"}]}
            ]}),
        ),
        (
            "mixed-then-without-when-valid-next",
            serde_json::json!({"when": "{{ true }}", "then": [
                {"then": [{"step": "done"}], "next": [{"step": "done"}]}
            ]}),
        ),
        (
            "mixed-invalid-step-valid-conditional",
            serde_json::json!({"when": "{{ true }}", "then": [
                {"step": null, "when": "x", "then": [{"step": "done"}]}
            ]}),
        ),
        // Review r5: conditions count by presence, whatever the value.
        (
            "when-plus-rhai-null",
            serde_json::json!({"when": "{{ true }}", "rhai": null, "then": [{"step": "done"}]}),
        ),
        (
            "when-null-plus-rhai",
            serde_json::json!({"when": null, "rhai": "true", "then": [{"step": "done"}]}),
        ),
        (
            "rhai-plus-when_rhai-number",
            serde_json::json!({"rhai": "true", "when_rhai": 1, "then": [{"step": "done"}]}),
        ),
        (
            "when-plus-when_rhai-null",
            serde_json::json!({"when": "{{ true }}", "when_rhai": null, "then": [{"step": "done"}]}),
        ),
    ];
    for (name, case) in rejected {
        let doc = playbook_with_case(case);
        assert!(!v.is_valid(&doc), "{name} must NOT validate:\n{doc}");
    }
}

/// Every list under a case `then:` / `else:` is non-empty (`minItems: 1`) and
/// every route requires the key that classifies it, matching what the local
/// runtime refuses when the playbook loads.  Unknown keys follow the
/// playbook-wide policy (owner decision: warnings until a future major release, errors only
/// under `--strict`), so the case objects stay OPEN, like the rest of the
/// schema: a schema that rejected them would fail playbooks that run.
#[test]
fn case_routes_are_typed_open_and_non_empty_all_the_way_down() {
    let s = committed();
    let defs = &s["$defs"];

    // Every list a case can hold: then-list, `then: {next: [...]}`, else, and
    // the nested legacy `then` / `next` lists.
    let lists = [
        ("ThenBlock list branch", &defs["ThenBlock"]["anyOf"][0]),
        ("SingleThen.next list branch", &defs["CaseNext"]["anyOf"][0]),
        ("case else", &defs["CaseCondition"]["properties"]["else"]),
        (
            "nested conditional then",
            &defs["CaseConditionalRoute"]["properties"]["then"],
        ),
        ("nested next", &defs["CaseNextRoute"]["properties"]["next"]),
    ];
    for (what, list) in lists {
        assert_eq!(list["items"]["$ref"], "#/$defs/CaseRoute", "{what}: {list}");
        assert_eq!(list["minItems"], 1, "{what} must not accept an empty list: {list}");
    }
    assert_eq!(defs["CaseNext"]["anyOf"][1]["$ref"], "#/$defs/CaseRoute");

    // A route is one of three objects, never a bare step name.
    let variants = defs["CaseRoute"]["anyOf"].as_array().expect("CaseRoute is an anyOf");
    let refs: Vec<&str> = variants.iter().map(|v| v["$ref"].as_str().unwrap()).collect();
    assert_eq!(
        refs,
        vec![
            "#/$defs/CaseStepRoute",
            "#/$defs/CaseConditionalRoute",
            "#/$defs/CaseNextRoute"
        ]
    );
    for (name, required) in [
        ("CaseStepRoute", serde_json::json!(["step"])),
        ("CaseConditionalRoute", serde_json::json!(["when", "then"])),
        ("CaseNextRoute", serde_json::json!(["next"])),
        ("SingleThen", serde_json::json!(["next"])),
    ] {
        let def = &defs[name];
        assert_eq!(def["type"], "object", "{name}");
        assert_eq!(def["required"], required, "{name}");
        assert!(
            def.get("additionalProperties").is_none(),
            "{name}: unknown keys are dialect warnings at runtime, so the schema must not reject them: {def}"
        );
    }

    // Review r5: the `anyOf` dispatches like the parser (`step`, then `then`,
    // then `next`, by key presence), so lower branches exclude higher keys.
    assert!(defs["CaseStepRoute"].get("not").is_none());
    assert_eq!(
        defs["CaseConditionalRoute"]["not"],
        serde_json::json!({"required": ["step"]})
    );
    assert_eq!(
        defs["CaseNextRoute"]["not"],
        serde_json::json!({"anyOf": [{"required": ["step"]}, {"required": ["then"]}]})
    );

    // `args` is parsed as a map, so the schema must not accept `args: [1]` or
    // `args: x` (review r2).  Null is the same as leaving it out.
    let args = &defs["CaseStepRoute"]["properties"]["args"];
    assert_eq!(
        args["type"],
        serde_json::json!(["object", "null"]),
        "CaseStepRoute.args must be object-or-null: {args}"
    );

    // The permissive `NextStep` model (a step's own `next:` stays lenient) is
    // not what the schema offers for case routes.
    assert!(
        defs.get("NextStep").is_none(),
        "case routes must use the strict CaseRoute"
    );
}

/// Review r3: the case entry must describe what the runtime reads: exactly
/// one condition out of `when`, `rhai` and its alias `when_rhai` (`oneOf`, so
/// two conditions do not validate, as at runtime), a required `then`, an
/// optional non-empty `else`, and unknown keys allowed (they are dialect
/// warnings, errors only under `--strict`).
#[test]
fn case_entry_matches_the_runtime() {
    let s = committed();
    let entry = &s["$defs"]["CaseCondition"];
    assert_eq!(entry["type"], "object", "{entry}");
    assert_eq!(entry["required"], serde_json::json!(["then"]), "{entry}");
    assert_eq!(entry["properties"]["then"]["$ref"], "#/$defs/ThenBlock");
    assert_eq!(entry["properties"]["else"]["items"]["$ref"], "#/$defs/CaseRoute");
    assert!(
        entry.get("additionalProperties").is_none(),
        "the case entry must stay open (unknown keys warn): {entry}"
    );
    assert!(
        entry.get("anyOf").is_none(),
        "anyOf would accept two conditions: {entry}"
    );

    let branches = entry["oneOf"].as_array().expect("the condition is a oneOf");
    let mut keys: Vec<&str> = branches
        .iter()
        .map(|b| {
            let required = b["required"].as_array().expect("each branch requires its key");
            assert_eq!(required.len(), 1, "{b}");
            let key = required[0].as_str().unwrap();
            assert_eq!(b["properties"][key]["type"], "string", "{b}");
            // Review r5: the other two keys are excluded by presence.
            let excluded: Vec<&str> = b["not"]["anyOf"]
                .as_array()
                .unwrap_or_else(|| panic!("{key} branch must exclude the other conditions: {b}"))
                .iter()
                .map(|n| n["required"][0].as_str().unwrap())
                .collect();
            assert_eq!(excluded.len(), 2, "{b}");
            assert!(!excluded.contains(&key), "{b}");
            key
        })
        .collect();
    keys.sort();
    assert_eq!(keys, vec!["rhai", "when", "when_rhai"]);
}

/// A numeric DSL field must accept a template expression, because real
/// playbooks write `lease_seconds: '{{ frame_lease_seconds }}'`. Typing these
/// as plain numbers broke both parsing and validation before `TemplatableF64`.
#[test]
fn numeric_fields_accept_templates() {
    let s = committed();
    // The field is `anyOf[$ref TemplatableF64, null]`, so follow the ref rather
    // than inspecting the wrapper — checking the wrapper passes for the wrong
    // reason and would keep passing if the target lost its string branch.
    let field = &s["$defs"]["FramePolicy"]["properties"]["lease_seconds"];
    let refs: Vec<&str> = field["anyOf"]
        .as_array()
        .expect("lease_seconds is an anyOf")
        .iter()
        .filter_map(|b| b.get("$ref").and_then(|r| r.as_str()))
        .collect();
    assert_eq!(
        refs,
        vec!["#/$defs/TemplatableF64"],
        "lease_seconds must resolve through TemplatableF64"
    );

    let target = serde_json::to_string(&s["$defs"]["TemplatableF64"]).unwrap();
    assert!(
        target.contains("\"type\":\"number\"") && target.contains("\"type\":\"string\""),
        "TemplatableF64 must accept BOTH a number and a template string; got {target}"
    );
}
