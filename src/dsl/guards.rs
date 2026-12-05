//! Guards that mix template tokens with text (review r10 #2).
//!
//! The server renders a `when:` that contains `{{ }}` as one template and
//! checks the rendered TEXT for truthiness (orchestrate-core
//! `TemplateRenderer::evaluate_condition`), so in `{{ x }} == 'y'` the `== 'y'`
//! is text and the guard is true whenever `x` renders anything.  The local
//! runtime now does the same (`noetl_executor::condition::evaluate_guard`);
//! CLI 8.0.1 evaluated the comparison instead.  Because that is almost never
//! what the author meant, and the branch taken changed, each such guard is a
//! `local_runtime` finding, refused by `--strict`.

use serde_yaml::Value;

use super::{aliases, Finding, RULE_LOCAL_RUNTIME};

/// One finding per step `when:` and per `when:` under the step's `next:` or
/// legacy `case:` whose text mixes `{{ }}` tokens with other text.
pub(super) fn mixed_guard_findings(workflow: &[Value]) -> Vec<Finding> {
    let mut out = Vec::new();
    for (i, step) in workflow.iter().enumerate() {
        let Some(map) = step.as_mapping() else { continue };
        let Some(label) = map.get(Value::from("step")).and_then(Value::as_str) else {
            continue;
        };
        let base = format!("workflow[{i}]");
        let mut leaves = Vec::new();
        aliases::strings(step, &base, &mut leaves);
        for (path, text) in leaves {
            let guard_path = path == format!("{base}.when")
                || (path.ends_with(".when")
                    && [".next", ".case"]
                        .iter()
                        .any(|k| path.strip_prefix(&base).is_some_and(|rest| rest.starts_with(k))));
            if !guard_path || !noetl_executor::condition::is_mixed_template_guard(text) {
                continue;
            }
            out.push(Finding {
                rule: RULE_LOCAL_RUNTIME,
                step: Some(label.to_string()),
                path,
                message: format!(
                    "mixed template guard `{}`: the server renders the whole text and treats it as truthy, so \
                     the text outside `{{{{ }}}}` is not evaluated (this is usually always true). Put the whole \
                     expression inside one `{{{{ }}}}`, e.g. `{{{{ x == 'y' }}}}`",
                    text.trim()
                ),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn findings(yaml: &str) -> Vec<(String, String)> {
        let steps: Vec<Value> = serde_yaml::from_str(yaml).unwrap();
        mixed_guard_findings(&steps)
            .into_iter()
            .map(|f| (f.step.unwrap(), f.path))
            .collect()
    }

    #[test]
    fn reports_each_mixed_guard_once_and_nothing_else() {
        let got = findings(
            r#"
- step: start
  when: "{{ a }} == 'x'"
  tool: {kind: shell, command: "echo {{ a }} == x", spec: {policy: {rules: [{when: "{{ a }} == 1"}]}}}
  next:
    arcs:
      - {step: b, when: "{{ a }} == 'y'"}
      - {step: c, when: "{{ a == 'y' }}"}
- step: b
  case:
    - when: "{{ x }} and {{ y }}"
      then: [{step: c}]
  next: [{step: c, when: "x == 'y'"}, {step: c, when: "  {{ ok }}  "}]
- step: c
"#,
        );
        assert_eq!(
            got,
            vec![
                ("start".to_string(), "workflow[0].when".to_string()),
                ("start".to_string(), "workflow[0].next.arcs[0].when".to_string()),
                ("b".to_string(), "workflow[1].case[0].when".to_string()),
            ]
        );
    }
}
