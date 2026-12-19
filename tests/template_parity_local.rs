//! Local template rendering is the server's minijinja renderer
//! (noetl/cli#130): `noetl_executor::template` renders with
//! `noetl_orchestrate_core::template::TemplateRenderer`, so filters, tests,
//! control structures, expressions and chainable undefined behave as on
//! `noetl/server`.  Library-level parity first, then whole local runs.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use noetl::PlaybookRunner;
use noetl_executor::template::{
    render_template, render_template_verbatim, render_template_with_result, render_value, renderer, template_context,
};
use noetl_orchestrate_core::template::TemplateRenderer;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// The runner's string context shapes: workload keys bare and as
/// `workload.<k>`, a step result's fields, its `data` object, a JSON list.
fn context() -> (HashMap<String, String>, HashMap<String, String>) {
    let v = vars(&[
        ("name", "Alice"),
        ("workload.name", "Alice"),
        ("count", "41"),
        ("workload.count", "41"),
        ("ratio", "2.5"),
        ("flag", "true"),
        ("zip", "007"),
        ("pw", "  inner pw  "),
        ("encoded", "QWxpY2U="),
        ("items", r#"["apple","banana","cherry"]"#),
        ("user", r#"{"email":"a@example.com","id":123}"#),
        ("user.email", "a@example.com"),
        ("fetch.data", r#"{"id":"42","rows":[{"n":1},{"n":2}],"next":null}"#),
        ("fetch.data.id", "42"),
        ("fetch.status_code", "200"),
    ]);
    let mut s = HashMap::new();
    s.insert(
        "fetch".to_string(),
        r#"{"status_code":200,"data":{"id":"42"}}"#.to_string(),
    );
    (v, s)
}

fn r(template: &str) -> String {
    let (v, s) = context();
    render_template(template, &v, &s).unwrap_or_else(|e| panic!("{template}: {e:#}"))
}

#[test]
fn the_shared_renderer_is_the_core_one() {
    let ctx: HashMap<String, serde_json::Value> = [("x".to_string(), json!([1, 2]))].into_iter().collect();
    assert_eq!(renderer().render("{{ x | length }}", &ctx).unwrap(), "2");
    assert_eq!(TemplateRenderer::new().render("{{ x | length }}", &ctx).unwrap(), "2");
}

#[test]
fn every_core_filter_renders_locally() {
    for (template, want) in [
        ("{{ name | b64encode }}", "QWxpY2U="),
        ("{{ encoded | b64decode }}", "Alice"),
        ("{{ items | tojson }}", r#"["apple","banana","cherry"]"#),
        ("{{ ('{\"a\": 1}' | fromjson).a }}", "1"),
        ("{{ missing | default('fallback') }}", "fallback"),
        ("{{ '3.9' | int + 1 }}", "4"),
        ("{{ count | float }}", "41.0"),
        ("{{ count | string ~ '!' }}", "41!"),
        ("{{ name | lower }}", "alice"),
        ("{{ name | upper }}", "ALICE"),
        ("[{{ pw | trim }}]", "[inner pw]"),
        ("{{ 'a-b-c' | split('-') | length }}", "3"),
        ("{{ items | join('/') }}", "apple/banana/cherry"),
        ("{{ items | first }}", "apple"),
        ("{{ items | last }}", "cherry"),
        ("{{ items | length }}", "3"),
        ("{{ user | keys | sort | join(',') }}", "email,id"),
        ("{{ user | values | length }}", "2"),
        (
            "{% for k, v in user | items | sort %}{{ k }}={{ v }};{% endfor %}",
            "email=a@example.com;id=123;",
        ),
        ("{{ user | get('id') }}", "123"),
        ("{{ name | safe }}", "Alice"),
    ] {
        assert_eq!(r(template), want, "{template}");
    }
}

#[test]
fn every_core_test_renders_locally() {
    for (template, want) in [
        ("{{ name is defined }}/{{ missing is defined }}", "True/False"),
        ("{{ missing is undefined }}/{{ name is undefined }}", "True/False"),
        ("{{ none is none }}/{{ fetch.data.next is none }}", "True/False"),
        (
            "{{ name is string }}/{{ zip is string }}/{{ count is string }}",
            "True/True/False",
        ),
        (
            "{{ count is number }}/{{ ratio is number }}/{{ zip is number }}",
            "True/True/False",
        ),
        ("{{ items is sequence }}/{{ user is sequence }}", "True/False"),
        ("{{ user is mapping }}/{{ items is mapping }}", "True/False"),
    ] {
        assert_eq!(r(template), want, "{template}");
    }
}

#[test]
fn control_structures_expressions_and_comments() {
    for (template, want) in [
        ("{% if flag %}on{% else %}off{% endif %}", "on"),
        ("{% for i in items %}{{ loop.index }}{{ i[0] }}{% endfor %}", "1a2b3c"),
        (
            "{% for row in fetch.data.rows %}{{ row.n * 10 }},{% endfor %}",
            "10,20,",
        ),
        ("{% set doubled = count * 2 %}{{ doubled }}", "82"),
        ("x{# not rendered #}y{{ zip }}", "xy007"),
        (
            "{{ count + 1 }} {{ count - 1 }} {{ 9 // 2 }} {{ 9 % 4 }} {{ 2 ** 5 }} {{ ratio * 2 }}",
            "42 40 4 1 32 5.0",
        ),
        ("{{ name ~ ':' ~ count }}", "Alice:41"),
        ("{{ name | replace('ice', 'an') }}", "Alan"),
        (
            "{{ count >= 41 }} {{ count < 41 }} {{ name == 'Alice' }} {{ zip != '7' }}",
            "True False True True",
        ),
        (
            "{{ 'banana' in items }} {{ 'lic' in name }} {{ 'id' in user }}",
            "True True True",
        ),
        (
            "{{ user.email }} {{ user['id'] }} {{ fetch.data.rows[1].n }} {{ fetch.data.rows.0.n }}",
            "a@example.com 123 2 1",
        ),
        ("{{ fetch.result.status_code }} {{ fetch.status_code + 1 }}", "200 201"),
        ("{{ 'yes' if count > 40 else 'no' }}", "yes"),
    ] {
        assert_eq!(r(template), want, "{template}");
    }
}

#[test]
fn chainable_undefined_renders_empty() {
    assert_eq!(r("[{{ missing }}]"), "[]");
    assert_eq!(r("[{{ missing.a.b }}]"), "[]");
    assert_eq!(r("{{ missing.a.b | default('x') }}"), "x");
    assert_eq!(r("[{{ user.nope.deeper }}]"), "[]");
    assert_eq!(r("{{name}}"), "Alice", "spacing inside the braces does not matter");
}

#[test]
fn malformed_templates_and_unknown_filters_fail_loudly() {
    let (v, s) = context();
    for template in [
        "{{ unclosed",
        "{% if %}x{% endif %}",
        "{% for x in items %}no end",
        "{{ name | nonexistent_filter }}",
        "{{ name is nonexistent_test }}",
        "{{ name.upper() }}",
    ] {
        assert!(render_template(template, &v, &s).is_err(), "{template}");
        assert!(render_value(&json!([template]), &v, &s).is_err(), "{template}");
    }
}

#[test]
fn substituted_values_are_never_rendered_again() {
    let v = vars(&[
        ("data", "{{ secret }}"),
        ("secret", "S3CRET"),
        ("stmt", "{% if true %}x{% endif %}"),
    ]);
    let none = HashMap::new();
    assert_eq!(
        render_template("{{ data }}|{{ stmt }}", &v, &none).unwrap(),
        "{{ secret }}|{% if true %}x{% endif %}"
    );
    let result = json!({"body": "{{ secret }}"});
    assert_eq!(
        render_template_with_result("{{ result.body }}", &v, &none, Some(&result)).unwrap(),
        "{{ secret }}"
    );
}

/// The local render equals the core renderer's over the same JSON context,
/// for a corpus of templates (errors included).
#[test]
fn parity_with_the_core_renderer_over_a_corpus() {
    let (v, s) = context();
    let result = json!({"status": 201, "items": [{"id": 7}, {"id": 9}], "cursor": null});
    let full = template_context(&v, &s, Some(&result), &|_, _| None);
    let core = TemplateRenderer::new();
    for template in [
        "plain",
        "{{ name }}",
        "{{ count * 3 - 1 }}",
        "{{ flag }} {{ not flag }}",
        "{{ items | map('upper') | join(',') }}",
        "{{ items | select('ne', 'banana') | list | length }}",
        "{{ user.email | split('@') | last }}",
        "{{ result.status }}:{{ result.items | map(attribute='id') | join('+') }}",
        "{{ result.cursor | default('end') }}",
        "{{ fetch.result.data.id }}{{ fetch.data.id }}",
        "[{% for i in result.items %}{{ i.id }}{% if not loop.last %},{% endif %}{% endfor %}]",
        "{{ missing.x.y }}",
        "{{ zip }}{{ zip | int }}",
        "{{ range(3) | list | tojson }}",
        "{{ x | nope }}",
        "{% if %}",
    ] {
        match (
            render_template_with_result(template, &v, &s, Some(&result)),
            core.render(template, &full),
        ) {
            (Ok(ours), Ok(theirs)) => assert_eq!(ours, theirs.trim(), "{template}"),
            (Err(_), Err(_)) => {}
            (ours, theirs) => panic!("{template}: local {ours:?}, core {theirs:?}"),
        }
        // The local `render_value` trims a leaf that stays a string, as
        // `render_template` trims.
        let leaf = |v: &serde_json::Value| match v {
            serde_json::Value::String(s) => serde_json::Value::String(s.trim().to_string()),
            other => other.clone(),
        };
        let value = json!({"k": template, "list": [template]});
        let ours = noetl_executor::template::render_value_typed(&value, &v, &s, Some(&result), &|_, _| None);
        match (ours, core.render_value(&value, &full)) {
            (Ok(ours), Ok(theirs)) => {
                assert_eq!(ours["k"], leaf(&theirs["k"]), "{template}");
                assert_eq!(ours["list"][0], leaf(&theirs["list"][0]), "{template}");
            }
            (Err(_), Err(_)) => {}
            (ours, theirs) => panic!("{template}: local {ours:?}, core {theirs:?}"),
        }
    }
}

/// Whitespace is data where the CLI renders verbatim; the string ids and
/// passwords never pass through a number.
#[test]
fn verbatim_rendering_keeps_strings_as_written() {
    let (v, s) = context();
    assert_eq!(render_template_verbatim("{{ pw }}", &v, &s).unwrap(), "  inner pw  ");
    assert_eq!(render_template_verbatim("{{ zip }}\n", &v, &s).unwrap(), "007\n");
    assert_eq!(
        render_template_verbatim("  no syntax  ", &v, &s).unwrap(),
        "  no syntax  "
    );
}

// ---------------------------------------------------------------------------
// Whole local runs.
// ---------------------------------------------------------------------------

fn write_playbook(name: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "noetl-minijinja-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("{name}.yaml"));
    std::fs::write(
        &file,
        format!(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{ name: {name} }}\nworkload:\n  name: Alice\n  \
             count: 41\n  ratio: 2.5\n  enabled: false\n  label: \"true\"\n  zip: \"007\"\n  items: [apple, banana, \
             cherry]\n  user: {{ email: a@example.com, id: 123 }}\n{body}"
        ),
    )
    .unwrap();
    file
}

fn run(file: PathBuf, vars: HashMap<String, String>) -> BTreeMap<String, String> {
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let outcome = PlaybookRunner::new(file.clone())
        .with_variables(vars)
        .with_quiet(true)
        .run()
        .expect("playbook runs");
    drop(scrub_lock);
    std::fs::remove_dir_all(file.parent().unwrap()).ok();
    assert_eq!(outcome.status, "ok", "{:?}", outcome.error);
    outcome.step_results
}

fn run_err(file: PathBuf) -> String {
    let scrub_lock = noetl_executor::secret_scrubber::test_lock();
    let err = PlaybookRunner::new(file.clone())
        .with_quiet(true)
        .run()
        .expect_err("playbook must fail");
    drop(scrub_lock);
    std::fs::remove_dir_all(file.parent().unwrap()).ok();
    format!("{err:#}")
}

/// A shell step's stdout (its result is `{"exit_code", "stdout", "stderr"}`).
fn stdout(results: &BTreeMap<String, String>, step: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(
        results
            .get(step)
            .unwrap_or_else(|| panic!("no step {step}: {results:?}")),
    )
    .unwrap();
    assert_eq!(value["exit_code"], 0, "{value}");
    value["stdout"].as_str().expect("stdout is a string").to_string()
}

/// Filters, numbers and booleans in a shell command, with the workload's own
/// types: a YAML number does arithmetic, a YAML boolean renders `False`, a
/// YAML string `"true"` stays the string, `"007"` stays `007`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_commands_render_filters_and_workload_types() {
    let file = write_playbook(
        "filters",
        r#"workflow:
  - step: start
    tool:
      kind: shell
      cmds:
        - |
          echo '{{ name | upper }}|{{ name | b64encode }}|{{ items | length }}|{{ items | join(",") }}|{{ items | tojson }}|{{ missing | default("dflt") }}|{{ count + 1 }}|{{ ratio * 2 }}|{{ zip }}|{{ label }}|{{ enabled }}|{{ user.email }}'
"#,
    );
    let results = run(file, HashMap::new());
    assert_eq!(
        stdout(&results, "start"),
        "ALICE|QWxpY2U=|3|apple,banana,cherry|[\"apple\",\"banana\",\"cherry\"]|dflt|42|5.0|007|true|False|a@example.com\n"
    );
}

/// `{% for %}`, `{% if %}`, `{% set %}`, `is defined`, `in` and a comment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_commands_render_control_structures() {
    let file = write_playbook(
        "control",
        r#"workflow:
  - step: start
    tool:
      kind: shell
      cmds:
        - |
          echo '{% for i in items %}{{ loop.index }}={{ i }};{% endfor %}|{% if enabled %}on{% else %}off{% endif %}|{% if count is number and count > 40 %}big{% endif %}|{{ missing is defined }}|{{ name is defined }}|{{ "lic" in name }}{# hidden #}|{% set t = count * 2 %}{{ t }}'
"#,
    );
    let results = run(file, HashMap::new());
    assert_eq!(
        stdout(&results, "start"),
        "1=apple;2=banana;3=cherry;|off|big|False|True|True|82\n"
    );
}

/// `set:` values render with the core's `render_value` (typed), and the next
/// step's templates read them with those types.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_blocks_render_typed_values() {
    let file = write_playbook(
        "set_block",
        r#"workflow:
  - step: start
    tool: { kind: noop }
    set:
      total: "{{ count + 1 }}"
      tags: "{{ items | map('upper') | list }}"
      flag: "{{ count > 40 }}"
      info: { who: "{{ name | lower }}", n: "{{ items | length }}" }
    next: [ { step: show } ]
  - step: show
    tool:
      kind: shell
      cmds:
        - |
          echo '{{ total + 1 }}|{{ tags | join("+") }}|{% if flag %}yes{% endif %}|{{ info.who }}-{{ info.n * 10 }}'
"#,
    );
    let results = run(file, HashMap::new());
    assert_eq!(stdout(&results, "show"), "43|APPLE+BANANA+CHERRY|yes|alice-30\n");
}

/// Codex r6 #2: a `set:` value that is null (a literal `null`, a template
/// rendering blank) reads as undefined in later templates, as on the server,
/// whose renderer binds a JSON null as undefined: `is defined` and `is none`
/// are false, `default` falls back.  An arc `set:` null overlays a durable
/// value only until its target completes, and an arc value over a durable
/// null gives the null (and its type) back afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_null_values_read_as_undefined() {
    let file = write_playbook(
        "set_null",
        r#"workflow:
  - step: start
    tool: { kind: noop }
    set:
      cursor: null
      ctx.blank: "{{ missing }}"
      page: 2
    next:
      arcs:
        - step: show
          set: { page: null, cursor: abc }
  - step: show
    tool:
      kind: shell
      cmds:
        - |
          echo '{{ page is defined }}|{{ page | default("p") }}|{{ cursor | default("c") }}'
    next: [ { step: after } ]
  - step: after
    tool:
      kind: shell
      cmds:
        - |
          echo '{{ cursor is defined }}|{{ cursor is none }}|{{ cursor | default("d") }}|[{{ cursor }}]|{{ ctx.cursor | default("x") }}|{{ blank is defined }}|{{ blank | default("b") }}|{{ page | default("p") }}'
"#,
    );
    let results = run(file, HashMap::new());
    assert_eq!(stdout(&results, "show"), "False|p|abc\n");
    assert_eq!(stdout(&results, "after"), "False|False|d|[]|x|False|b|2\n");
}

/// A loop over a minijinja expression, with the iterator a number.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop_in_renders_an_expression() {
    let file = write_playbook(
        "loop_expr",
        r#"workflow:
  - step: start
    loop: { in: "{{ range(3) | list }}", iterator: n }
    tool: { kind: shell, cmds: ["echo {{ n * 10 }}"] }
"#,
    );
    let results = run(file, HashMap::new());
    let list: serde_json::Value = serde_json::from_str(&results["start"]).unwrap();
    let outs: Vec<&str> = list
        .as_array()
        .expect("a loop result is a list")
        .iter()
        .map(|item| item["stdout"].as_str().unwrap())
        .collect();
    assert_eq!(outs, vec!["0\n", "10\n", "20\n"]);
}

/// An http `body:` renders like the server's command builder: filters, a
/// whole list / map through `render_to_value`, a boolean, an undefined name
/// as null.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_body_renders_filters_and_whole_values() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
        .mount(&server)
        .await;
    let file = write_playbook(
        "http_body",
        r#"workflow:
  - step: start
    tool:
      kind: http
      method: POST
      url: "{{ endpoint }}/typed"
      headers: { X-Token: "{{ name | b64encode }}" }
      body:
        token: "{{ name | b64encode }}"
        items: "{{ items }}"
        n: "{{ count + 1 }}"
        flag: "{{ enabled }}"
        label: "{{ label }}"
        nothing: "{{ missing }}"
        user: "{{ user }}"
        count_items: "{{ items | length }}"
        json_text: "{{ user | tojson }}"
"#,
    );
    let vars = [("endpoint".to_string(), server.uri())].into_iter().collect();
    run(file, vars);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let req = &requests[0];
    assert_eq!(req.headers.get("x-token").unwrap().to_str().unwrap(), "QWxpY2U=");
    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(
        body,
        json!({
            "token": "QWxpY2U=",
            "items": ["apple", "banana", "cherry"],
            "n": 42,
            "flag": false,
            "label": true,
            "nothing": null,
            "user": {"email": "a@example.com", "id": 123},
            "count_items": 3,
            "json_text": {"email": "a@example.com", "id": 123},
        })
    );
}

/// Codex r1 P1: an http `json:` leaf that is a whole `{{ fetch.data }}` over
/// a prior result object holding `null` arrives as that object (the core's
/// `| tojson` retry), not as minijinja's map display sent as a string; a
/// leaf that stays a string still keeps its surrounding whitespace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_json_keeps_whole_objects_with_null_and_padded_strings() {
    let server = MockServer::start().await;
    let page = json!({ "next_cursor": null, "items": [1, 2] });
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/send"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "ok": true })))
        .mount(&server)
        .await;
    let file = write_playbook(
        "http_json_null",
        r#"workflow:
  - step: fetch
    tool: { kind: http, method: GET, url: "{{ endpoint }}/page" }
    next: [ { step: send } ]
  - step: send
    tool:
      kind: http
      method: POST
      url: "{{ endpoint }}/send"
      json:
        payload: "{{ fetch.data }}"
        pad: "{{ '  padded  ' }}"
        around: "  {{ name }}  "
        literal: "  padded  "
"#,
    );
    let vars = [("endpoint".to_string(), server.uri())].into_iter().collect();
    run(file, vars);
    let requests = server.received_requests().await.unwrap();
    let sent: Vec<_> = requests.iter().filter(|r| r.url.path() == "/send").collect();
    assert_eq!(sent.len(), 1, "{requests:?}");
    let body: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(
        body,
        json!({
            "payload": {"next_cursor": null, "items": [1, 2]},
            "pad": "  padded  ",
            "around": "  Alice  ",
            "literal": "  padded  ",
        })
    );
    assert!(body["payload"].is_object(), "{body}");
    assert!(body["payload"]["next_cursor"].is_null(), "{body}");
}

/// Codex r1 P2: a loop iterator and a transition `args:` key that shadow the
/// workload string `label: "true"` leave it a string once their scope ends
/// (its type record is saved and put back with its text).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_shadows_keep_the_workload_type() {
    let file = write_playbook(
        "scoped_types",
        r#"workflow:
  - step: start
    loop: { in: "{{ [1, 2] }}", iterator: label }
    tool: { kind: shell, cmds: ["echo {{ label is number }}"] }
    next: [ { step: after_loop } ]
  - step: after_loop
    tool: { kind: shell, cmds: ["echo '{{ label is string }}|{{ label }}'"] }
    next: [ { step: shadowed, args: { label: 5 } } ]
  - step: shadowed
    tool: { kind: shell, cmds: ["echo '{{ label is number }}|{{ label }}'"] }
    next: [ { step: after_args } ]
  - step: after_args
    tool: { kind: shell, cmds: ["echo '{{ label is string }}|{{ label }}'"] }
"#,
    );
    let results = run(file, HashMap::new());
    let list: serde_json::Value = serde_json::from_str(&results["start"]).unwrap();
    for item in list.as_array().expect("a loop result is a list") {
        assert_eq!(item["stdout"], "True\n", "{list}");
    }
    assert_eq!(stdout(&results, "after_loop"), "True|true\n");
    assert_eq!(stdout(&results, "shadowed"), "True|5\n");
    assert_eq!(stdout(&results, "after_args"), "True|true\n");
}

/// Codex r4 #1: a sub-playbook reads an inherited parent binding with the
/// parent's type: the workload strings `"true"` and `"42"` stay strings in
/// the child's template engine (`{{ flag }}`, `is string`, `workload.flag`),
/// exactly as the parent itself renders them, instead of being re-read from
/// their text as a boolean and a number.  Types are observed through shell
/// stdout, where the engine's view is printed as text.  A `noop` result and a
/// `set:` value are rendered like the server's command builder, which retypes
/// every rendered string (`"true"` becomes a boolean, a literal one too), so
/// those are compared child against parent rather than against fixed strings.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sub_playbook_keeps_inherited_workload_types() {
    let steps = |prefix: &str, next: &str| {
        format!(
            r#"  - step: {prefix}start
    tool: {{ kind: shell, cmds: ["echo '{{{{ flag is string }}}}|{{{{ n is string }}}}|{{{{ flag }}}}|{{{{ n }}}}|{{{{ workload.flag is string }}}}'"] }}
    set: {{ {prefix}copied_flag: "{{{{ flag }}}}", {prefix}copied_n: "{{{{ n }}}}" }}
    next: [ {{ step: {prefix}check }} ]
  - step: {prefix}check
    tool: {{ kind: shell, cmds: ["echo '{{{{ {prefix}copied_flag is string }}}}|{{{{ {prefix}copied_n is string }}}}|{{{{ {prefix}copied_flag }}}}|{{{{ {prefix}copied_n }}}}'"] }}
    next: [ {{ step: {prefix}last }} ]
  - step: {prefix}last
    tool:
      kind: noop
      result:
        flag: "{{{{ flag }}}}"
        n: "{{{{ n }}}}"
        literal_flag: "true"
        literal_n: "42"
        copied_flag: "{{{{ {prefix}copied_flag }}}}"
        copied_n: "{{{{ {prefix}copied_n }}}}"
        types: "{{{{ {prefix}start.stdout }}}}"
        copied_types: "{{{{ {prefix}check.stdout }}}}"
{next}"#
        )
    };
    let dir = write_playbook("inherit_types_dir", "workflow: []\n")
        .parent()
        .unwrap()
        .to_path_buf();
    std::fs::write(
        dir.join("child.yaml"),
        format!(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{ name: child }}\nworkflow:\n{}",
            steps("c_", "")
        ),
    )
    .unwrap();
    let parent = dir.join("parent.yaml");
    std::fs::write(
        &parent,
        format!(
            "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{ name: parent }}\nworkload:\n  flag: \"true\"\n  \
             n: \"42\"\nworkflow:\n{}  - step: call\n    tool: {{ kind: playbook, path: child.yaml, return_result: \
             true }}\n",
            steps("p_", "    next: [ { step: call } ]\n")
        ),
    )
    .unwrap();
    let results = run(parent, HashMap::new());
    // The parent's template engine sees the workload strings as strings.
    assert_eq!(stdout(&results, "p_start"), "True|True|true|42|True\n");
    let parent_view: serde_json::Value = serde_json::from_str(&results["p_last"]).unwrap();
    let child_view: serde_json::Value = serde_json::from_str(&results["call"]).unwrap();
    // A string leaf of the noop result is trimmed, as the server trims it.
    assert_eq!(parent_view["types"], "True|True|true|42|True", "{parent_view}");
    assert!(parent_view["copied_types"].is_string(), "{parent_view}");
    // The noop result retypes `{{ flag }}` exactly as it retypes a literal
    // `"true"` (server command-builder parity), not because the binding lost
    // its type.
    assert_eq!(parent_view["flag"], parent_view["literal_flag"], "{parent_view}");
    assert_eq!(parent_view["n"], parent_view["literal_n"], "{parent_view}");
    // The child prints the same types and builds the same result: it does
    // not reinterpret the inherited `"true"` / `"42"` as a boolean / number.
    assert_eq!(child_view["types"], parent_view["types"], "{child_view}");
    assert_eq!(child_view["copied_types"], parent_view["copied_types"]);
    assert_eq!(
        child_view, parent_view,
        "the child renders inherited bindings like the parent"
    );
}

/// A malformed template fails the run instead of running the text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_template_fails_the_run() {
    for (name, cmd) in [
        ("unknown_filter", "echo '{{ name | nonexistent_filter }}'"),
        ("bad_if", "echo '{% if %}x{% endif %}'"),
        ("unclosed", "echo '{{ name'"),
    ] {
        let file = write_playbook(
            name,
            &format!("workflow:\n  - step: start\n    tool:\n      kind: shell\n      cmds:\n        - \"{cmd}\"\n"),
        );
        let err = run_err(file);
        assert!(err.to_lowercase().contains("template"), "{name}: {err}");
    }
}

/// Codex r5 #1: a typed option (`capture:`, `timeout_seconds:`) written as a
/// statement-only template (`{% if %}…{% endif %}`, no `{{`) is deferred to
/// dispatch like an expression template, rendered there and typed, instead
/// of being refused at load as a literal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_options_take_statement_only_templates() {
    let file = write_playbook(
        "statement_options",
        r#"workflow:
  - step: start
    tool:
      kind: shell
      cmds: ["echo captured"]
      capture: "{% if enabled %}false{% else %}true{% endif %}"
      timeout_seconds: "{% if count > 40 %}30{% else %}0{% endif %}"
"#,
    );
    let results = run(file, HashMap::new());
    assert_eq!(stdout(&results, "start"), "captured\n");
}

/// Codex r5 #1: a statement-only typed option is still checked once rendered,
/// and an unclosed `{%` in one fails the run as an unclosed template tag,
/// like an unclosed `{{` does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn statement_only_typed_options_are_checked_at_dispatch() {
    for (name, option, needle) in [
        (
            "statement_bad_capture",
            "capture: \"{% if enabled %}yes{% else %}maybe{% endif %}\"",
            "capture",
        ),
        ("statement_unclosed_capture", "capture: \"{% if enabled\"", "template"),
        (
            "statement_unclosed_timeout",
            "timeout_seconds: \"{{ count\"",
            "template",
        ),
    ] {
        let head = "workflow:\n  - step: start\n    tool:\n      kind: shell\n      cmds: [\"echo x\"]\n";
        let file = write_playbook(name, &format!("{head}      {option}\n"));
        let err = run_err(file);
        assert!(err.to_lowercase().contains(needle), "{name}: {err}");
    }
}

/// Codex r5 #2: rebinding a workload list to a string of the very same text
/// (`set: {ctx.items: "<its YAML text>"}`) makes it that string: the stale
/// collection record no longer wins because the text matches.  Templates see
/// a string, and a loop over `{{ items }}` splits the string (the core's
/// `evaluate_loop`) instead of iterating the old list.  `workload.items`,
/// which the `set:` does not write, stays the list.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_same_text_rebinding_drops_the_collection_type() {
    let file = write_playbook(
        "same_text_rebind",
        r#"workflow:
  - step: start
    tool: { kind: shell, cmds: ["echo '{{ items is sequence }}|{{ items is string }}|{{ items | length }}'"] }
    set: { ctx.items: "- apple\n- banana\n- cherry" }
    next: [ { step: check } ]
  - step: check
    tool:
      kind: shell
      cmds:
        - "echo '{{ items is sequence }}|{{ items is string }}|{{ ctx.items is string }}|{{ items | length }}|{{ workload.items is sequence }}'"
    next: [ { step: each } ]
  - step: each
    loop: { in: "{{ items }}", iterator: it }
    tool: { kind: shell, cmds: ["echo '{{ it }}'"] }
"#,
    );
    let results = run(file, HashMap::new());
    assert_eq!(stdout(&results, "start"), "True|False|3\n");
    assert_eq!(stdout(&results, "check"), "False|True|True|25|True\n");
    let list: serde_json::Value = serde_json::from_str(&results["each"]).unwrap();
    let outs: Vec<&str> = list
        .as_array()
        .expect("a loop result is a list")
        .iter()
        .map(|item| item["stdout"].as_str().unwrap())
        .collect();
    assert_eq!(outs, vec!["- apple\n", "- banana\n", "- cherry\n"]);
}

/// Codex r5 #2: a transition arg holding the workload list's exact text, and
/// a loop iterator, shadow the list only while their scope lasts: inside it
/// `items` is the string / number, afterwards the list again (its collection
/// record is saved and put back with its text).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_shadows_restore_the_collection_type() {
    let file = write_playbook(
        "scoped_collections",
        r#"workflow:
  - step: start
    tool: { kind: shell, cmds: ["echo '{{ items is sequence }}'"] }
    next: [ { step: shadowed, args: { items: "- apple\n- banana\n- cherry" } } ]
  - step: shadowed
    tool: { kind: shell, cmds: ["echo '{{ items is sequence }}|{{ items is string }}|{{ items | length }}'"] }
    next: [ { step: after_args } ]
  - step: after_args
    tool: { kind: shell, cmds: ["echo '{{ items is sequence }}|{{ items | length }}'"] }
    next: [ { step: looped } ]
  - step: looped
    loop: { in: "{{ [1] }}", iterator: items }
    tool: { kind: shell, cmds: ["echo '{{ items is number }}'"] }
    next: [ { step: after_loop } ]
  - step: after_loop
    tool: { kind: shell, cmds: ["echo '{{ items is sequence }}|{{ items | join(\"+\") }}'"] }
"#,
    );
    let results = run(file, HashMap::new());
    assert_eq!(stdout(&results, "start"), "True\n");
    assert_eq!(stdout(&results, "shadowed"), "False|True|25\n");
    assert_eq!(stdout(&results, "after_args"), "True|3\n");
    let list: serde_json::Value = serde_json::from_str(&results["looped"]).unwrap();
    for item in list.as_array().expect("a loop result is a list") {
        assert_eq!(item["stdout"], "True\n", "{list}");
    }
    assert_eq!(stdout(&results, "after_loop"), "True|apple+banana+cherry\n");
}
