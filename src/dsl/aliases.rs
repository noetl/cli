//! Template-reference scanning shared by the guard checks ([`super::guards`]):
//! the string leaves of a step, the `{{ }}` expressions in a text, and the
//! dotted references in an expression.
//!
//! The local runtime binds the server's result aliases (noetl/cli#131):
//! `<name>.data` (orchestrate-core `build_context`'s synthetic alias) and the
//! `steps.<name>` namespace (the stored worker envelope, `{status, context:
//! {result: {status, context: {status, data, ...}}}}`), in their dotted form.
//! The local renderer looks a reference up by its exact text, so the bracket
//! form (`steps['fetch'].status`, `fetch['data'].id`) would stay unresolved
//! text: each such reference is a `local_runtime` finding, refused by
//! `--strict`.  So is a `steps.<name>` reference to a field the local
//! envelope leaves out ([`omitted_envelope_field`]: `context.command_id`,
//! `context.call_index`, the stored-result `context.result.reference`, the
//! tool's `duration_ms`, an async `kind: playbook` call's `execution_id`,
//! ...), also inside a pipeline task's data, and a step-result reference to
//! an async call's `execution_id` (`<call>.execution_id`,
//! [`async_result_field`]; the flattened `<pipe>.execution_id` only when the
//! server can flatten the pipeline map; a pipeline's own
//! `<label>.execution_id` only in the later tasks of that pipeline,
//! [`StepPositions::live_labels`];
//! and `output.execution_id` in the `set:` of the async call or its
//! pipeline, [`async_output_field`]).  So is an indexed or unquoted subscript of the
//! namespace (`steps.each[0].status`, `steps[name]`), which ends the dotted
//! reference.  A bracket form whose quoted component is no dotted identifier
//! (`steps['a.b']`) has no dotted rewrite: its finding recommends renaming
//! the step instead, as does a dotted reference to a step whose name is no
//! dotted identifier (`steps.my-step.status`; the local runtime binds no
//! `steps.<name>` for such a step).  A step named
//! `<other>.data` is one too ([`colliding_name_findings`]): locally its own
//! fields win over `<other>`'s alias.

use std::collections::{HashMap, HashSet};

use serde_yaml::Value;

use super::{Finding, RULE_LOCAL_RUNTIME};

/// Every bracket-form reference to a result alias (`steps[...]`,
/// `<known-step>['data']`), every indexed or unquoted subscript of the
/// `steps` namespace (`steps.each[0].status`, `steps[name]`), every dotted
/// `steps.<name>` reference to a step whose name is no dotted identifier
/// (`steps.my-step.status`), every `steps.<name>` reference to an omitted
/// envelope field ([`omitted_envelope_field`]) and every result reference to
/// an async `kind: playbook` call's child `execution_id`
/// ([`async_result_field`]) inside a `{{ }}` expression of each workflow
/// step, once per step and reference.
pub(super) fn alias_findings(workflow: &[Value], step_names: &HashSet<String>) -> Vec<Finding> {
    let async_calls = async_playbook_calls(workflow);
    let mut out = Vec::new();
    for (i, step) in workflow.iter().enumerate() {
        let Some(map) = step.as_mapping() else { continue };
        let Some(label) = map.get(Value::from("step")).and_then(Value::as_str) else {
            continue;
        };
        let mut seen: HashSet<String> = HashSet::new();
        let mut leaves = Vec::new();
        let base = format!("workflow[{i}]");
        strings(step, &base, &mut leaves);
        let scopes = output_scopes(step, &base);
        let positions = StepPositions::new(step);
        for (path, text) in leaves {
            // The step's own async task labels a template here sees bound.
            let live = positions.live_labels(text);
            let guard = positions.is_guard(text);
            // The innermost `set:` scope (a task's, not the step's).
            let scope = scopes
                .iter()
                .filter(|(at, _)| under_path(&path, at))
                .max_by_key(|(at, _)| at.len())
                .map(|(_, scope)| *scope);
            for expr in expressions(text) {
                for (folded, raw) in references(expr) {
                    let output_async =
                        scope.is_some_and(|scope| async_output_field(&folded, scope, label, &async_calls));
                    let found = reference_finding(
                        expr,
                        &folded,
                        raw,
                        &live,
                        step_names,
                        &async_calls,
                        output_async,
                        guard,
                        &mut seen,
                    );
                    let Some(message) = found else { continue };
                    out.push(Finding {
                        rule: RULE_LOCAL_RUNTIME,
                        step: Some(label.to_string()),
                        path: path.clone(),
                        message,
                    });
                }
            }
        }
    }
    out
}

/// The finding message for one reference ([`references`]: `folded` from
/// `raw`, a slice of `expr`) in a step, if it is one and was not reported
/// for this step yet (`seen`).  `live`: the step's own async pipeline task
/// labels bound where the reference is ([`StepPositions::live_labels`]).
/// `output_async`: the reference reads an async call's child `execution_id`
/// through a `set:`'s `output` ([`async_output_field`]).  `guard`: the
/// reference is in a guard ([`StepPositions::is_guard`]), which resolves
/// array indexes.
#[allow(clippy::too_many_arguments)]
fn reference_finding(
    expr: &str,
    folded: &str,
    raw: &str,
    live: &HashSet<String>,
    step_names: &HashSet<String>,
    async_calls: &AsyncCalls,
    output_async: bool,
    guard: bool,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let offset = raw.as_ptr() as usize - expr.as_ptr() as usize;
    let namespace = folded == "steps" || folded.starts_with("steps.");
    // An indexed or unquoted subscript (`steps.each[0].status`,
    // `steps[name]`, `steps['a'][0]`) ends the dotted reference, so the
    // local renderer, which binds dotted keys only, never resolves it
    // (codex r3 #2).
    if namespace {
        if let Some(end) = subscript_tail(expr, offset + raw.len()) {
            let shown = expr[offset..end].trim();
            if !seen.insert(shown.to_string()) {
                return None;
            }
            return Some(match dotted_rewrite(shown) {
                // An array index inside the envelope data: plain templates
                // bind object keys only, so the dotted rewrite is no fix
                // either (codex r13 #1).
                Some(dotted) if data_index(&dotted) => format!(
                    "`{shown}`: the local runtime binds the `steps.<name>` envelope's data in plain templates \
                     only by object keys, not array indexes (only a loop step's entries, `steps.<name>.0`), so \
                     this indexed subscript stays unresolved text, and no dotted form reads it. Read the array \
                     in a `when:` guard (guards resolve array indexes) or loop over it, or run it with \
                     `--runtime distributed`"
                ),
                Some(dotted) => format!(
                    "`{shown}`: the local runtime binds the `steps.<name>` envelope only by dotted keys \
                     (a loop entry as `steps.<name>.0`), so this subscript stays unresolved text. Write \
                     `{dotted}`, or run it with `--runtime distributed`"
                ),
                None => format!(
                    "`{shown}`: the local runtime binds the `steps.<name>` envelope only by dotted keys, so \
                     this computed subscript stays unresolved text, and no dotted form reads it. Run it with \
                     `--runtime distributed`"
                ),
            });
        }
    }
    // A dotted reference to a step named `my-step` or `1st`: the local
    // runtime binds no `steps.<name>` for it (codex r3 #3), and on the server
    // `steps.my-step` is a subtraction.
    if raw == folded {
        if let Some(name) = unsafe_step_name(expr, offset, raw, step_names) {
            let shown = format!("steps.{name}");
            if !seen.insert(shown.clone()) {
                return None;
            }
            return Some(format!(
                "`{shown}`: `{name}` is no dotted identifier, so the local runtime binds no `steps.{name}` \
                 envelope, and no dotted form reads it on the server either. Rename the step (letters, \
                 digits and `_`), or run it with `--runtime distributed`"
            ));
        }
    }
    // A dotted array index below a non-loop step's envelope data: plain
    // templates bind object keys only; a `when:` guard resolves it (codex
    // r13 #1).
    if raw == folded && !guard && envelope_data_index(folded, async_calls) {
        if !seen.insert(raw.to_string()) {
            return None;
        }
        return Some(format!(
            "`{raw}`: the local runtime binds the `steps.<name>` envelope's data in plain templates only by \
             object keys, not array indexes, so this indexed path stays unresolved text. Read the array in a \
             `when:` guard (guards resolve array indexes) or loop over it, or run it with `--runtime distributed`"
        ));
    }
    let bracket = raw != folded && is_result_alias(folded, step_names);
    let omitted = omitted_envelope_field(folded, async_calls);
    let async_result = output_async || async_result_field(folded, live, async_calls);
    if !(bracket || omitted.is_some() || async_result) || !seen.insert(raw.to_string()) {
        return None;
    }
    // A bracket form is reported as such (its dotted rewrite, if it reads an
    // omitted field, is reported once written).
    Some(match (omitted, undotted_component(raw)) {
        (Some(field), _) if !bracket => format!(
            "`{raw}` reads `{field}` of the server's `steps.<name>` envelope, a server-only or \
             nondeterministic field the local runtime leaves out, so it is undefined locally. Run it with \
             `--runtime distributed`"
        ),
        _ if async_result && !bracket => format!(
            "`{raw}` reads the child `execution_id` of an async `kind: playbook` call, which only the \
             server has (the local child runs in-process), so it is undefined locally. Run it with \
             `--runtime distributed`"
        ),
        // No dotted rewrite reads the same path (`steps.a.b` is step `a`'s
        // `b`, codex r2 #4).
        (_, Some(name)) => format!(
            "`{raw}`: the local runtime binds the server's result aliases (`steps.<name>`, `<name>.data`) \
             only in dotted form, so this bracket form stays unresolved text, and `{name}` is no dotted \
             identifier, so no dotted form reads the same path. Rename the step (letters, digits and `_`), \
             or run it with `--runtime distributed`"
        ),
        _ => format!(
            "`{raw}`: the local runtime binds the server's result aliases (`steps.<name>`, `<name>.data`) \
             only in dotted form, so this bracket form stays unresolved text. Write `{folded}`, or run it \
             with `--runtime distributed`"
        ),
    })
}

/// Whether a dotted `steps.<name>...` path has a numeric component below the
/// position of a loop step's entry index (`steps.<name>.<i>`): an array index
/// inside the envelope data, which plain templates never bind
/// (`bind_children_into` descends objects only; codex r13 #1).
fn data_index(dotted: &str) -> bool {
    dotted
        .split('.')
        .skip(3)
        .any(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// [`data_index`] for a dotted reference to a non-loop workflow step's
/// envelope (a loop entry carries no data, so anything below it is undefined
/// on both runtimes).
fn envelope_data_index(reference: &str, async_calls: &AsyncCalls) -> bool {
    let mut parts = reference.split('.');
    let (Some("steps"), Some(name)) = (parts.next(), parts.next()) else {
        return false;
    };
    async_calls.workflow_steps.contains(name) && !async_calls.loop_steps.contains(name) && data_index(reference)
}

/// The end of the subscripts right after a reference ending at byte `at`
/// (spaces allowed before the first `[`): every `[...]` group (nested
/// brackets and quoted text included) and the dotted names between and after
/// them; `None` when no `[` follows.
fn subscript_tail(expr: &str, at: usize) -> Option<usize> {
    let bytes = expr.as_bytes();
    let rest = expr.get(at..)?;
    let mut i = at + (rest.len() - rest.trim_start().len());
    if bytes.get(i) != Some(&b'[') {
        return None;
    }
    while bytes.get(i) == Some(&b'[') {
        let mut depth = 0usize;
        let mut quote: Option<u8> = None;
        loop {
            let Some(&c) = bytes.get(i) else {
                return Some(expr.len());
            };
            i += 1;
            match (quote, c) {
                (Some(q), c) if c == q => quote = None,
                (Some(_), _) => {}
                (None, b'\'' | b'"') => quote = Some(c),
                (None, b'[') => depth += 1,
                (None, b']') => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.') {
            i += 1;
        }
    }
    Some(expr[..i].trim_end_matches('.').len())
}

/// The dotted spelling of a subscripted `steps` reference, when every
/// subscript is a literal index (`[0]`) or a quoted dotted identifier
/// (`['a']`): `steps.each[0].status` -> `steps.each.0.status`.
fn dotted_rewrite(shown: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = shown;
    while let Some(c) = rest.chars().next() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
            out.push(c);
            rest = &rest[1..];
        } else if c.is_whitespace() {
            rest = &rest[c.len_utf8()..];
        } else if c == '[' {
            let close = rest.find(']')?;
            let inner = rest[1..close].trim();
            let name = if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit()) {
                inner
            } else {
                let q = inner.chars().next().filter(|q| *q == '\'' || *q == '"')?;
                let name = inner.strip_prefix(q)?.strip_suffix(q)?;
                if !is_identifier(name) {
                    return None;
                }
                name
            };
            out.push('.');
            out.push_str(name);
            rest = &rest[close + 1..];
        } else {
            return None;
        }
    }
    Some(out)
}

/// A step name that is no dotted identifier (`my-step`, `1st`), read by a
/// dotted `steps.<name>` reference (`raw`, at byte `offset` of `expr`): the
/// expression text right after `steps.` starts with the name, followed by
/// no identifier character.  A dotted name of identifiers (`a.b`) is not
/// one: there the server's `steps.a.b` reads step `a`'s `b`.  The longest
/// such name.
fn unsafe_step_name<'a>(expr: &str, offset: usize, raw: &str, step_names: &'a HashSet<String>) -> Option<&'a str> {
    if !raw.starts_with("steps.") {
        return None;
    }
    let after = &expr[offset + "steps.".len()..];
    step_names
        .iter()
        .map(String::as_str)
        .filter(|name| !name.split('.').all(is_identifier))
        .filter(|name| {
            after.strip_prefix(*name).is_some_and(|tail| {
                !tail
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            })
        })
        .max_by_key(|name| name.len())
}

/// A step whose name collides with another step's result alias `<other>.data`
/// (or `<other>.data.<x>`, any depth).  The server resolves `a.data.x` to
/// step `a`'s `data`, the local runtime to step `a.data`'s own field `x` (its
/// explicit binding wins over the alias, review r7 #2).  One `local_runtime`
/// finding per such step, at its name, naming both steps.
///
/// A step named `steps` or `steps.<x>` is not one: as on the server, the
/// `steps` namespace wins over it locally (noetl/cli#131).
pub(super) fn colliding_name_findings(workflow: &[Value], step_names: &HashSet<String>) -> Vec<Finding> {
    let mut out = Vec::new();
    for (i, step) in workflow.iter().enumerate() {
        let Some(name) = step.get("step").and_then(Value::as_str) else {
            continue;
        };
        if name == "steps" || name.starts_with("steps.") {
            continue;
        }
        // The nearest such step (`a.data` for `a.data.data`).
        let owner = name.rmatch_indices(".data").map(|(at, _)| &name[..at]).find(|owner| {
            let after = &name[owner.len() + ".data".len()..];
            (after.is_empty() || after.starts_with('.')) && step_names.contains(*owner)
        });
        let Some(owner) = owner else { continue };
        let message = format!(
            "a step named `{name}` collides with step `{owner}`'s result alias `{owner}.data`: the server \
             resolves `{name}.<x>` to step `{owner}`'s result, the local runtime to step `{name}`'s own \
             field `<x>`. Rename the step, or run it with `--runtime distributed`"
        );
        out.push(Finding {
            rule: RULE_LOCAL_RUNTIME,
            step: Some(name.to_string()),
            path: format!("workflow[{i}].step"),
            message,
        });
    }
    out
}

/// Whether a dotted reference is a server result alias: `steps.<x>...` or
/// `<known-step>.data...`.
pub(super) fn is_result_alias(reference: &str, step_names: &HashSet<String>) -> bool {
    let mut parts = reference.split('.');
    let (Some(head), Some(second)) = (parts.next(), parts.next()) else {
        return false;
    };
    head == "steps" || (second == "data" && step_names.contains(head))
}

/// The fields of the server's `steps.<name>` envelope the local runtime
/// deliberately leaves out (noetl/cli#131), relative to the envelope (a loop
/// step's per-iteration entry, `steps.<name>.<i>`, has only
/// `context.command_id` of them, [`LOOP_ENTRY_OMITTED_FIELD`]):
///
/// - `context.command_id`, `context.call_index`: the server's dispatch ids;
/// - `context.error`: only on a failed call, which ends a local run;
/// - `context.result.reference`: the stored-result reference (`{ref, ...}`,
///   a `noetl://` URI) the server keeps for an over-budget result;
/// - `context.result.context.<f>` for the worker `ToolResult`'s
///   nondeterministic or server-only fields `duration_ms`, `error`,
///   `child_execution_id`, `pending_callback`.
///
/// Plus, for an async `kind: playbook` call ([`AsyncCalls`]), its child
/// `execution_id` ([`ASYNC_CALL_OMITTED_FIELD`]).
const OMITTED_ENVELOPE_FIELDS: &[&[&str]] = &[
    &["context", "command_id"],
    &["context", "call_index"],
    &["context", "error"],
    &["context", "result", "reference"],
    &["context", "result", "context", "duration_ms"],
    &["context", "result", "context", "error"],
    &["context", "result", "context", "child_execution_id"],
    &["context", "result", "context", "pending_callback"],
];

/// The only [`OMITTED_ENVELOPE_FIELDS`] entry a distributed loop step's
/// per-iteration entry (`steps.<name>.<i>`: `{status, context: {status,
/// command_id}}`) carries (codex r7 #1).
const LOOP_ENTRY_OMITTED_FIELD: &[&str] = &["context", "command_id"];

/// The child `execution_id` in the data of an async `kind: playbook` call
/// (no `return_result: true`): the worker's `{status, execution_id, path,
/// async: true}`; locally `{status: "started", path, async: true}`, since
/// the child runs in-process and has no server execution id.
const ASYNC_CALL_OMITTED_FIELD: &[&str] = &["context", "result", "context", "data", "execution_id"];

/// The async `kind: playbook` calls (`kind: playbook` without
/// `return_result: true`) of a workflow, whose child `execution_id` the
/// local runtime leaves out.  Loop steps are left out of `steps` and
/// `tasks`: their `steps.<name>` entries carry no data, and their result is
/// the iteration list.  A loop pipeline's tasks still bind their results for
/// the later tasks of each iteration, so they are kept in `loop_tasks`, for
/// those intra-pipeline references only (codex r6 #2).
#[derive(Debug, Default, PartialEq)]
pub(super) struct AsyncCalls {
    /// The steps whose tool is one.
    pub steps: HashSet<String>,
    /// Each tool-pipeline step with the labels of its tasks that are one
    /// (codex r3 #4).
    pub tasks: HashMap<String, HashSet<String>>,
    /// The same for each loop tool-pipeline step: only a later task's
    /// `<label>.execution_id` reads them.
    pub loop_tasks: HashMap<String, HashSet<String>>,
    /// The `tasks` steps with a task whose result is never an object (a
    /// `kind: noop` with a literal scalar or list `result:`): the server's
    /// `flatten_task_sequence_data` leaves their `{label: result}` map as is,
    /// so no flattened `<pipe>.execution_id` exists on either runtime
    /// (codex r7 #3).
    pub unflattened: HashSet<String>,
    /// Every workflow step name: only `steps.<one of them>` has an envelope
    /// whose omitted fields are worth a finding (codex r8 #4).
    pub workflow_steps: HashSet<String>,
    /// The loop steps among them: their `steps.<name>` is the iteration
    /// list, so only an index path (`steps.<name>.<i>...`) reads an entry.
    pub loop_steps: HashSet<String>,
}

/// Whether a pipeline task's result is never a JSON object, on either
/// runtime: a `kind: noop` with an explicit `result:` that is a literal
/// scalar or a list (a template, a mapping, a null and a string that may
/// parse as a JSON object are not, conservatively).  A string the renderer
/// types as null (`""`, `"null"`, `"None"`, surrounding whitespace allowed)
/// is not either: the noop then returns its default object (codex r8 #2).
fn never_object_result(spec: &Value) -> bool {
    if spec.get("kind").and_then(Value::as_str) != Some("noop") {
        return false;
    }
    match spec.get("result") {
        Some(Value::Bool(_) | Value::Number(_) | Value::Sequence(_)) => true,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            !text.contains("{{") && !trimmed.starts_with('{') && !matches!(trimmed, "" | "null" | "None")
        }
        _ => false,
    }
}

/// A pipeline item's tool spec ([`pipeline_task`]); an unnamed flat task
/// is its own spec (its result lands under `""`, still in the map the
/// server's `flatten_task_sequence_data` tests).
fn task_spec(item: &Value) -> &Value {
    pipeline_task(item).map_or(item, |(_, spec)| spec)
}

/// Whether a tool map is an async `kind: playbook` call.
fn is_async_call(tool: &Value) -> bool {
    if tool.get("kind").and_then(Value::as_str) != Some("playbook") {
        return false;
    }
    let returns = match tool.get("return_result") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.trim().eq_ignore_ascii_case("true"),
        _ => false,
    };
    !returns
}

/// The [`AsyncCalls`] of a workflow: steps whose `tool:` is one, and the
/// labelled tasks of a `tool: [...]` pipeline that are one (flat `{name:
/// <label>, kind: playbook, ...}` or nested `{<label>: {kind: playbook,
/// ...}}`, the shapes `load_local` reads).
pub(super) fn async_playbook_calls(workflow: &[Value]) -> AsyncCalls {
    let mut calls = AsyncCalls::default();
    for step in workflow {
        let Some(name) = step.get("step").and_then(Value::as_str) else {
            continue;
        };
        let looped = is_loop_step(step);
        calls.workflow_steps.insert(name.to_string());
        if looped {
            calls.loop_steps.insert(name.to_string());
        }
        match step.get("tool") {
            // A loop pipeline is not skipped wholesale: its later tasks read
            // the earlier ones' results in each iteration (codex r6 #2).
            Some(Value::Sequence(items)) => {
                // The result map holds the LAST task under each label (codex
                // r8 #3): a label is async, or never an object, only by that
                // task.  An empty label (`name: ""`, which the parser
                // accepts) is still tracked: its async call makes the
                // flattened `<pipe>.execution_id` read the child id (codex
                // r12 #2).
                let last = last_task_by_label(items);
                let labels: HashSet<String> = last
                    .iter()
                    .filter(|(_, spec)| is_async_call(spec))
                    .map(|(label, _)| label.to_string())
                    .collect();
                let scalar = last.values().any(|spec| never_object_result(spec));
                if !labels.is_empty() && !looped && scalar {
                    calls.unflattened.insert(name.to_string());
                }
                if !labels.is_empty() {
                    let map = if looped {
                        &mut calls.loop_tasks
                    } else {
                        &mut calls.tasks
                    };
                    map.insert(name.to_string(), labels);
                }
            }
            Some(tool) if !looped && is_async_call(tool) => {
                calls.steps.insert(name.to_string());
            }
            _ => {}
        }
    }
    calls
}

/// Each label of a pipeline's tasks (`""` for an unnamed one, whose result
/// lands under `""`) with the spec of the last task under it, which is the
/// one whose result the `{label: result}` map keeps (codex r8 #3).
fn last_task_by_label(items: &[Value]) -> HashMap<&str, &Value> {
    let mut last = HashMap::new();
    for item in items {
        let label = pipeline_task(item).map_or("", |(label, _)| label);
        last.insert(label, task_spec(item));
    }
    last
}

/// Whether a step has a (non-null) `loop:`.
fn is_loop_step(step: &Value) -> bool {
    step.get("loop").is_some_and(|l| !l.is_null())
}

/// A pipeline item's label and tool spec: flat `{name: <label>, kind: ...}`
/// or nested `{<label>: {kind: ...}}`, the shapes `load_local` reads.
fn pipeline_task(item: &Value) -> Option<(&str, &Value)> {
    pipeline_task_at(item).map(|(label, spec, _)| (label, spec))
}

/// [`pipeline_task`], plus whether the item is nested (its fields sit below
/// `tool[j].<label>`).
fn pipeline_task_at(item: &Value) -> Option<(&str, &Value, bool)> {
    if super::pipeline_item_is_flat(item) {
        // An absent (or non-string) flat name is the empty label, as the
        // parser reads it (codex r13 #2).
        Some((item.get("name").and_then(Value::as_str).unwrap_or(""), item, false))
    } else {
        let map = item.as_mapping().filter(|m| m.len() == 1)?;
        let (k, v) = map.iter().next()?;
        Some((k.as_str()?, v, true))
    }
}

/// Where, in step `i`, a `set:` sees `output` as a result whose async child
/// `execution_id` the local runtime leaves out (codex r6 #1): the leaf-path
/// prefix of each such `set:` with what `output` is there.
///
/// - A non-loop step's own `set:` (`workflow[i].set`): `output` is the
///   step's result, read as `<step>` ([`OutputScope::Step`]);
/// - an async `kind: playbook` pipeline task's `set:` (`workflow[i].tool[j].set`,
///   nested `workflow[i].tool[j].<label>.set`), also in a loop pipeline:
///   `output` is that call's result ([`OutputScope::AsyncCall`]).
fn output_scopes(step: &Value, base: &str) -> Vec<(String, OutputScope)> {
    let mut out = Vec::new();
    if !is_loop_step(step) {
        out.push((format!("{base}.set"), OutputScope::Step));
    }
    if let Some(Value::Sequence(items)) = step.get("tool") {
        for (j, item) in items.iter().enumerate() {
            let Some((label, spec, nested)) = pipeline_task_at(item) else {
                continue;
            };
            if is_async_call(spec) {
                let at = if nested {
                    format!("{base}.tool[{j}].{label}.set")
                } else {
                    format!("{base}.tool[{j}].set")
                };
                out.push((at, OutputScope::AsyncCall));
            }
        }
    }
    out
}

/// The address of a template leaf, a `&str` borrowed from the step as
/// [`strings`] returns it: [`StepPositions`] tells leaves apart by it, not by
/// their path, so no map key spelling (a tool field named `when`, a key
/// holding `.` or `[`) can pass for a DSL position (codex r13 #1).
pub(super) fn leaf_addr(text: &str) -> usize {
    text.as_ptr() as usize
}

/// The addresses of every leaf [`strings`] finds in `value` (an empty text,
/// which holds no template and shares a dangling address, left out).
fn leaf_addrs(value: &Value) -> HashSet<usize> {
    let mut leaves = Vec::new();
    strings(value, "", &mut leaves);
    leaves
        .into_iter()
        .filter(|(_, text)| !text.is_empty())
        .map(|(_, text)| leaf_addr(text))
        .collect()
}

/// Where the template leaves of one workflow step sit, by DSL position, as
/// the local runtime evaluates them (`playbook_runner`).
struct StepPositions {
    /// The leaves the runtime evaluates as guards ([`guard_leaves`]).
    guards: HashSet<usize>,
    /// The step's pipeline tasks (`tool: [...]`), in order.
    tasks: Vec<TaskPosition>,
}

/// One pipeline task's leaves and the async task labels they see
/// ([`StepPositions::live_labels`]).
struct TaskPosition {
    /// Every leaf of the task item.
    leaves: HashSet<usize>,
    /// The leaves of its `input:` block (`input`, else `args`, when a map,
    /// as `load_local` reads it), keys included.
    input: HashSet<usize>,
    /// The keys `bind_task_input` binds from it.
    input_keys: HashSet<String>,
    /// The async result paths below the [`Self::input_keys`] whose value
    /// copies an async result live where the `input:` renders
    /// ([`copied_async_results`]): they hold that result in the rest of the
    /// task, so they stay (or become) live there (codex r14, r15 #2).
    input_live: HashSet<String>,
    /// The async result paths bound when the task starts: the labels of the
    /// earlier tasks whose last task under the label is an async call (codex
    /// r8 #3) and that no later `set:` key rebound, plus the dotted paths a
    /// `set:` value copied such a result to ([`copied_async_results`]).
    before: HashSet<String>,
}

impl StepPositions {
    fn new(step: &Value) -> Self {
        let guards = guard_leaves(step);
        let mut tasks = Vec::new();
        if let Some(Value::Sequence(items)) = step.get("tool") {
            // A label bound before a task holds the result of the last task
            // under it so far (codex r8 #3): a later non-async task with the
            // same label replaces an earlier async one's result.  An
            // unnamed task's result lands under `""`, which no template names.
            let mut before: HashSet<String> = HashSet::new();
            for item in items {
                let spec = task_spec(item);
                let (input, input_keys) = match spec.get("input").or_else(|| spec.get("args")) {
                    Some(block @ Value::Mapping(map)) => (
                        leaf_addrs(block),
                        map.keys().filter_map(Value::as_str).map(str::to_string).collect(),
                    ),
                    _ => (HashSet::new(), HashSet::new()),
                };
                // `bind_task_input` renders every value against the bindings
                // before the task (`before`); a key whose value copies a live
                // async result holds it in the rest of the task.
                let input_live: HashSet<String> = match spec.get("input").or_else(|| spec.get("args")) {
                    Some(Value::Mapping(map)) => map
                        .iter()
                        .filter_map(|(k, v)| Some((k.as_str()?, v)))
                        .filter(|(k, _)| is_identifier(k))
                        .flat_map(|(k, v)| copied_async_results(k, v, &before))
                        .collect(),
                    _ => HashSet::new(),
                };
                // What the task's tool fields and `set:` see live.
                let in_task = in_task_paths(&before, &input_keys, &input_live);
                tasks.push(TaskPosition {
                    leaves: leaf_addrs(item),
                    input,
                    input_keys,
                    input_live,
                    before: before.clone(),
                });
                let async_task = is_async_call(spec);
                if let Some((label, _)) = pipeline_task(item) {
                    if !label.is_empty() {
                        // The task's result replaces the whole label.
                        drop_root(&mut before, label);
                        if async_task {
                            before.insert(label.to_string());
                        }
                    }
                }
                // `run_pipeline` then applies the task's rendered `set:`
                // pairs over the label bindings: a key named like a label
                // rebinds it for the later tasks.  The values render in the
                // task's scope (`run_task`, `output` the task's result)
                // before any is applied, so a value copying an async result
                // live there (`output` of an async task, a live path, the
                // key itself when live) makes the key, or the path below it
                // the result lands at, live: provenance propagating, paths
                // kept (codex r14, r15 #2); any other value (a literal, a
                // template naming none of them, a field of the result such
                // as its `execution_id`) holds no async result.
                if let Some(Value::Mapping(set)) = spec.get("set") {
                    let mut sources = in_task.clone();
                    if async_task {
                        sources.insert("output".to_string());
                    }
                    for (key, value) in set.iter().filter_map(|(k, v)| Some((k.as_str()?, v))) {
                        drop_root(&mut before, key);
                        if is_identifier(key) {
                            before.extend(copied_async_results(key, value, &sources));
                        }
                    }
                }
            }
        }
        StepPositions { guards, tasks }
    }

    /// Whether `leaf` is a guard ([`Self::guards`]), which resolves array
    /// indexes.
    fn is_guard(&self, leaf: &str) -> bool {
        self.guards.contains(&leaf_addr(leaf))
    }

    /// The dotted paths holding the result of one of the step's own async
    /// `kind: playbook` pipeline tasks that a template at `leaf` sees bound
    /// (a label, or a path a rebinding copied the result to), mirroring
    /// `run_pipeline` (codex r7 #2, r13 #2, #3, r15 #2):
    ///
    /// - in pipeline task `k`'s `input:` block: the async labels of the tasks
    ///   before `k` (`bind_task_input` renders every value before binding
    ///   any);
    /// - in the rest of task `k` (its tool fields and `set:`): the same,
    ///   minus the paths under the keys of its `input:`, which
    ///   `bind_task_input` binds over them first, plus the paths below those
    ///   `input:` keys where the value copies a live async result
    ///   ([`copied_async_results`]);
    /// - an earlier task's `set:` key named like a label rebinds it (applied
    ///   after the label is bound), so it is not live in the later tasks,
    ///   unless its value copies an async result (`output` of an async task,
    ///   a live path): then the path the result lands at is live there,
    ///   whatever the key's name;
    /// - anywhere else, none: `run_pipeline` restores the labels' previous
    ///   bindings when the task sequence ends, so the step's `set:`, `next:`,
    ///   `case:` (and `when:`, `args:`, `loop:`, other steps) see a label as
    ///   whatever workflow or workload variable it names on both runtimes.
    ///   There the results are read as `<pipe>.<label>` ([`AsyncCalls::tasks`]).
    ///
    /// A loop pipeline's tasks run the same way each iteration.
    fn live_labels(&self, leaf: &str) -> HashSet<String> {
        let at = leaf_addr(leaf);
        let Some(task) = self.tasks.iter().find(|task| task.leaves.contains(&at)) else {
            return HashSet::new();
        };
        if task.input.contains(&at) {
            task.before.clone()
        } else {
            in_task_paths(&task.before, &task.input_keys, &task.input_live)
        }
    }
}

/// The first dotted component of a live async result path.
fn path_head(path: &str) -> &str {
    path.split('.').next().unwrap_or("")
}

/// Drop every live path under `name` (`name` and `name.<...>`): a binding
/// of `name` replaces its whole value.
fn drop_root(live: &mut HashSet<String>, name: &str) {
    live.retain(|path| path_head(path) != name);
}

/// The live async result paths in the rest of a task (its tool fields and
/// `set:`): those bound before it, minus every path under an `input:` key
/// (`bind_task_input` binds over it), plus the paths the `input:` values
/// copied ([`TaskPosition::input_live`]).
fn in_task_paths(
    before: &HashSet<String>,
    input_keys: &HashSet<String>,
    input_live: &HashSet<String>,
) -> HashSet<String> {
    before
        .iter()
        .filter(|path| !input_keys.contains(path_head(path)))
        .chain(input_live.iter())
        .cloned()
        .collect()
}

/// The dotted paths at which a rebinding value bound to `key` (an `input:`
/// or `set:` value, any shape) holds an async call's result, given the paths
/// `live` where it renders (the async labels, the paths earlier rebindings
/// copied a result to, `output` for an async task's own `set:`).  Each
/// string leaf sits at `key` plus its path in the value (`wrapped.child`
/// for `{wrapped: {child: ...}}`, list items as `.<index>`); a `{{ }}`
/// reference `r` in it copies:
///
/// - a live path `r` itself, or `r.data` (the object holding
///   `execution_id`): the result lands at the leaf;
/// - a live path below `r` (`r.<rest>`): it lands at the leaf's `.<rest>`;
/// - anything else, also a field of a live result (`r.execution_id`): no
///   async result, so nothing (codex r14, r15 #2: paths are preserved, not
///   collapsed to the key).
///
/// Conservative otherwise: a reference anywhere in the leaf counts, through
/// filters and concatenation, keys included.
fn copied_async_results(key: &str, value: &Value, live: &HashSet<String>) -> Vec<String> {
    let mut leaves = Vec::new();
    strings(value, "", &mut leaves);
    let mut out = Vec::new();
    for (path, text) in &leaves {
        let at = format!("{key}{}", path.replace('[', ".").replace(']', ""));
        for expr in expressions(text) {
            for (folded, _) in references(expr) {
                for source in live {
                    if *source == folded || folded.strip_prefix(source.as_str()) == Some(".data") {
                        out.push(at.clone());
                    } else if let Some(rest) = source
                        .strip_prefix(folded.as_str())
                        .filter(|rest| rest.starts_with('.'))
                    {
                        out.push(format!("{at}{rest}"));
                    }
                }
            }
        }
    }
    out
}

/// The addresses ([`leaf_addr`]) of the leaves of workflow step `step` that
/// the local runtime evaluates as guards (`evaluate_guard`), by DSL
/// position: the step's `when:` (`execute_step`), each `next: [{step,
/// when}]` target's and each `next: {arcs: [{step, when}]}` arc's `when:`
/// (`evaluate_next` / `transition_fires`), and a legacy `case:` entry's
/// `when:` plus the `when:` of every route below its `then:` / `else:`
/// (`route_cases`, `execute_case_routes`; routes classified like the parser,
/// `case_route_keys`).  Nothing else, whatever its key is named: a tool
/// field below a map key named `when` is a plain template (codex r13 #1).
pub(super) fn guard_leaves(step: &Value) -> HashSet<usize> {
    let mut guards = HashSet::new();
    add_guard(step.get("when"), &mut guards);
    match step.get("next") {
        // `NextSpec::Targets` (a list of names has no `when`).
        Some(Value::Sequence(targets)) => {
            for target in targets {
                add_guard(target.get("when"), &mut guards);
            }
        }
        // `NextSpec::Router`: a map is always a router.
        Some(router @ Value::Mapping(_)) => {
            if let Some(Value::Sequence(arcs)) = router.get("arcs") {
                for arc in arcs {
                    add_guard(arc.get("when"), &mut guards);
                }
            }
        }
        _ => {}
    }
    if let Some(Value::Sequence(cases)) = step.get("case") {
        for case in cases {
            // `WhenCondition::Simple` (a `rhai:` condition is no guard).
            add_guard(case.get("when"), &mut guards);
            match case.get("then") {
                Some(Value::Sequence(routes)) => case_route_guards(routes, &mut guards),
                Some(then @ Value::Mapping(_)) => match then.get("next") {
                    Some(Value::Sequence(routes)) => case_route_guards(routes, &mut guards),
                    Some(route @ Value::Mapping(_)) => case_route_guards(std::slice::from_ref(route), &mut guards),
                    _ => {}
                },
                _ => {}
            }
            if let Some(Value::Sequence(routes)) = case.get("else") {
                case_route_guards(routes, &mut guards);
            }
        }
    }
    guards
}

/// Add a guard leaf: a string `when:` value.
fn add_guard(when: Option<&Value>, guards: &mut HashSet<usize>) {
    if let Some(Value::String(text)) = when {
        if !text.is_empty() {
            guards.insert(leaf_addr(text));
        }
    }
}

/// The guards of legacy case routes (`then:` / `else:` lists), classified by
/// key presence like the parser (`case_route_keys`): a `{step, when}` route's
/// `when:`; a `{when, then}` route's `when:` and its `then:` routes'; a
/// `{next}` route's `next:` routes'.
fn case_route_guards(routes: &[Value], guards: &mut HashSet<usize>) {
    use noetl_executor::playbook::{
        case_route_keys, CASE_CONDITIONAL_ROUTE_KEYS, CASE_NEXT_ROUTE_KEYS, CASE_STEP_ROUTE_KEYS,
    };
    for route in routes {
        let Some(map) = route.as_mapping() else { continue };
        let Some(keys) = case_route_keys(map) else { continue };
        if keys == CASE_STEP_ROUTE_KEYS {
            add_guard(route.get("when"), guards);
        } else if keys == CASE_CONDITIONAL_ROUTE_KEYS {
            add_guard(route.get("when"), guards);
            if let Some(Value::Sequence(then)) = route.get("then") {
                case_route_guards(then, guards);
            }
        } else if keys == CASE_NEXT_ROUTE_KEYS {
            if let Some(Value::Sequence(next)) = route.get("next") {
                case_route_guards(next, guards);
            }
        }
    }
}

/// What `output` is in a `set:` ([`output_scopes`]).
#[derive(Clone, Copy, Debug, PartialEq)]
enum OutputScope {
    /// The step's own result: `output.<rest>` reads `<step>.<rest>`.
    Step,
    /// An async `kind: playbook` call's result.
    AsyncCall,
}

/// Whether leaf `path` is the field `field` or below it.
fn under_path(path: &str, field: &str) -> bool {
    path.strip_prefix(field)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.') || rest.starts_with('['))
}

/// Whether a dotted reference in a `set:` whose `output` is `scope`
/// ([`output_scopes`]) of step `step` reads an async call's child
/// `execution_id` through `output` (`output.execution_id`,
/// `output.data.execution_id`; for a pipeline step's own `set:`, also
/// `output.<label>.execution_id`, as [`async_result_field`] reads
/// `<step>.<rest>`).
fn async_output_field(reference: &str, scope: OutputScope, step: &str, async_calls: &AsyncCalls) -> bool {
    let Some(rest) = reference.strip_prefix("output.") else {
        return false;
    };
    match scope {
        // No intra-pipeline reading here: `output` is the whole result.
        OutputScope::Step => async_result_field(&format!("{step}.{rest}"), &HashSet::new(), async_calls),
        OutputScope::AsyncCall => {
            let parts: Vec<&str> = rest.split('.').collect();
            matches!(parts.as_slice(), ["execution_id", ..] | ["data", "execution_id", ..])
        }
    }
}

/// The omitted envelope field (`context.command_id`, ...) a dotted
/// `steps.<name>...` reference reads, at or below it; `None` for any other
/// reference.  For the async `kind: playbook` calls ([`AsyncCalls`]), the
/// child `execution_id` in the step's data
/// (`context.result.context.data.execution_id`) or in a pipeline task's
/// (`context.result.context.data.<label>.execution_id`) is omitted too.
pub(super) fn omitted_envelope_field(reference: &str, async_calls: &AsyncCalls) -> Option<String> {
    let parts: Vec<&str> = reference.split('.').collect();
    if parts.len() < 3 || parts[0] != "steps" {
        return None;
    }
    // Only a workflow step has an envelope (codex r8 #4): `steps.unknown.*`
    // is undefined on both runtimes.
    if !async_calls.workflow_steps.contains(parts[1]) {
        return None;
    }
    let rest = &parts[2..];
    // A loop step's `steps.<name>` is its iteration list: only an index
    // path reads an entry (`steps.each.0.context.command_id`), and anything
    // else below the list (`steps.each.context.command_id`) is undefined on
    // both runtimes; an index below a non-loop step's envelope
    // (`steps.normal.0.context.command_id`) is too (codex r8 #4).
    let index = !rest[0].is_empty() && rest[0].bytes().all(|b| b.is_ascii_digit());
    if async_calls.loop_steps.contains(parts[1]) {
        // A distributed loop entry carries only `status`, `context.status`
        // and `context.command_id`, so only the last is an omitted field
        // there; any other path below the entry
        // (`steps.each.0.context.result.reference`) is undefined on both
        // runtimes (codex r7 #1).
        return (index && rest[1..].starts_with(LOOP_ENTRY_OMITTED_FIELD)).then(|| LOOP_ENTRY_OMITTED_FIELD.join("."));
    }
    if index {
        return None;
    }
    if let Some(field) = OMITTED_ENVELOPE_FIELDS.iter().find(|field| rest.starts_with(field)) {
        return Some(field.join("."));
    }
    if async_calls.steps.contains(parts[1]) && rest.starts_with(ASYNC_CALL_OMITTED_FIELD) {
        return Some(ASYNC_CALL_OMITTED_FIELD.join("."));
    }
    let labels = async_calls.tasks.get(parts[1])?;
    let data = &ASYNC_CALL_OMITTED_FIELD[..4];
    match rest.strip_prefix(data)? {
        [label, "execution_id", ..] if labels.contains(*label) => {
            Some(format!("{}.{label}.execution_id", data.join(".")))
        }
        _ => None,
    }
}

/// Whether a dotted step-result reference reads the child `execution_id` of
/// an async `kind: playbook` call ([`AsyncCalls`]), which the local result
/// (`{status: "started", path, async: true}`) leaves out:
///
/// - `<call>.execution_id`, `<call>.data.execution_id`;
/// - for a pipeline step `<pipe>` with such a task `<label>`:
///   `<pipe>.<label>.execution_id`, `<pipe>.data.<label>.execution_id`,
///   and the flattened `<pipe>.execution_id` / `<pipe>.data.execution_id`
///   unless a task's result is never an object (only an all-object pipeline
///   map is flattened on the server, codex r7 #3: [`AsyncCalls::unflattened`]);
/// - `<label>.execution_id` / `<label>.data.execution_id` for a label in
///   `live`, the step's own async task labels bound where the reference is
///   ([`StepPositions::live_labels`]).
pub(super) fn async_result_field(reference: &str, live: &HashSet<String>, async_calls: &AsyncCalls) -> bool {
    let parts: Vec<&str> = reference.split('.').collect();
    let reads_id = |rest: &[&str]| matches!(rest, ["execution_id", ..] | ["data", "execution_id", ..]);
    let Some((head, rest)) = parts.split_first() else {
        return false;
    };
    if async_calls.steps.contains(*head) && reads_id(rest) {
        return true;
    }
    if let Some(labels) = async_calls.tasks.get(*head) {
        let found = match rest {
            ["data", label, below @ ..] | [label, below @ ..] if labels.contains(*label) => {
                matches!(below, ["execution_id", ..])
            }
            // The flattened form (codex r7 #3).
            _ => !async_calls.unflattened.contains(*head) && reads_id(rest),
        };
        if found {
            return true;
        }
    }
    // Inside the pipeline itself, also a loop pipeline (codex r6 #2), after
    // the async task ran (codex r7 #2), at a label or a path a rebinding
    // copied the result to (codex r15 #2).
    live.iter().any(|path| {
        let root: Vec<&str> = path.split('.').collect();
        parts.len() > root.len() && parts[..root.len()] == root[..] && reads_id(&parts[root.len()..])
    })
}

/// The first quoted subscript component of a bracket-form reference that is
/// no dotted identifier (`a.b` in `steps['a.b'].status`, `my-step`), which
/// therefore has no dotted rewrite.
fn undotted_component(raw: &str) -> Option<&str> {
    let mut at = 0;
    while let Some(offset) = raw.get(at..).and_then(|rest| rest.find('[')) {
        let open = at + offset;
        match quoted_subscript(raw, open) {
            Some((name, next)) => {
                if !is_identifier(name) {
                    return Some(name);
                }
                at = next;
            }
            None => at = open + 1,
        }
    }
    None
}

/// Whether `name` can be a dotted reference component: `[A-Za-z_][A-Za-z0-9_]*`.
pub(crate) fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Every string leaf (map values and sequence items) with its path, plus
/// every map KEY that holds a `{{ }}` template: both runtimes render
/// structured mapping keys (review r12 #3).  A key's path is the path of its
/// value.
pub(super) fn strings<'a>(value: &'a Value, path: &str, out: &mut Vec<(String, &'a str)>) {
    match value {
        Value::String(s) => out.push((path.to_string(), s)),
        Value::Sequence(items) => {
            for (j, item) in items.iter().enumerate() {
                strings(item, &format!("{path}[{j}]"), out);
            }
        }
        Value::Mapping(map) => {
            for (k, v) in map {
                let key = match k {
                    Value::String(s) => s.clone(),
                    other => serde_yaml::to_string(other).unwrap_or_default().trim().to_string(),
                };
                if let Value::String(s) = k {
                    if s.contains("{{") {
                        out.push((format!("{path}.{key}"), s));
                    }
                }
                strings(v, &format!("{path}.{key}"), out);
            }
        }
        Value::Tagged(t) => strings(&t.value, path, out),
        _ => {}
    }
}

/// The bodies of the `{{ ... }}` expressions in `text`.
pub(super) fn expressions(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else { break };
        out.push(&after[..end]);
        rest = &after[end + 2..];
    }
    out
}

/// Dotted identifiers (`a.b.c`) outside string literals, with a quoted
/// bracket component folded into the dotted form (`steps["fetch"].status`,
/// `fetch['data'].id` -> `steps.fetch.status`, `fetch.data.id`; review r12
/// #3).  A name right after a `.` or `|` (attribute access on a literal, a
/// filter) is not a reference head.
pub(super) fn identifiers(expr: &str) -> Vec<String> {
    references(expr).into_iter().map(|(folded, _)| folded).collect()
}

/// [`identifiers`], each with the text it was folded from.
pub(super) fn references(expr: &str) -> Vec<(String, &str)> {
    let bytes = expr.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let c = bytes[i];
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if c == b'\'' || c == b'"' {
            quote = Some(c);
            i += 1;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            let mut reference = String::new();
            loop {
                let from = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.') {
                    i += 1;
                }
                reference.push_str(&expr[from..i]);
                match quoted_subscript(expr, i) {
                    Some((name, next)) => {
                        reference.push('.');
                        reference.push_str(name);
                        i = next;
                    }
                    None => break,
                }
            }
            let prev = expr[..start].trim_end().as_bytes().last().copied();
            if !matches!(prev, Some(b'.') | Some(b'|')) {
                let raw = expr[start..i].trim_end_matches('.');
                out.push((reference.trim_end_matches('.').to_string(), raw));
            }
            continue;
        }
        i += 1;
    }
    out
}

/// A `["name"]` / `['name']` subscript starting at byte `at`: the quoted
/// name and the offset after the `]`.
fn quoted_subscript(expr: &str, at: usize) -> Option<(&str, usize)> {
    let rest = expr.get(at..)?.strip_prefix('[')?;
    let inner = rest.trim_start();
    let q = inner.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let body = &inner[1..];
    let end = body.find(q)?;
    let name = &body[..end];
    let after = body[end + 1..].trim_start().strip_prefix(']')?;
    Some((name, expr.len() - after.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review r7 #2: a step named `<other>.data` (at any depth) is one
    /// finding naming both steps; other dotted names are quiet, and so are
    /// `steps` / `steps.<x>`, which the namespace wins over on both runtimes
    /// (noetl/cli#131).
    #[test]
    fn steps_colliding_with_a_result_alias_are_reported() {
        let yaml =
            "- step: a\n- step: a.data\n- step: a.data.data\n- step: a.datax\n- step: b.data\n- step: a.x\n- step: steps.a\n- step: steps\n- step: steps.data\n";
        let steps: Vec<Value> = serde_yaml::from_str(yaml).unwrap();
        let names: HashSet<String> = steps.iter().map(|s| s["step"].as_str().unwrap().to_string()).collect();
        let got = colliding_name_findings(&steps, &names);
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.step.as_deref().unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![("workflow[1].step", "a.data"), ("workflow[2].step", "a.data.data")],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
        assert!(
            got[0]
                .message
                .contains("named `a.data` collides with step `a`'s result alias `a.data`"),
            "{got:#?}"
        );
        assert!(got[1].message.contains("with step `a.data`'s result alias"), "{got:#?}");
    }

    /// noetl/cli#131: a `steps.<name>` reference to a field the local
    /// envelope leaves out is a finding (once per step and reference, also
    /// through a loop entry and below the field); every other `steps.<name>`
    /// path is quiet.
    #[test]
    fn omitted_envelope_fields_are_reported() {
        for (reference, field) in [
            ("steps.a.context.command_id", Some("context.command_id")),
            ("steps.a.context.call_index", Some("context.call_index")),
            ("steps.a.context.error.message", Some("context.error")),
            (
                "steps.a.context.result.context.duration_ms",
                Some("context.result.context.duration_ms"),
            ),
            (
                "steps.a.context.result.context.error",
                Some("context.result.context.error"),
            ),
            (
                "steps.a.context.result.context.child_execution_id",
                Some("context.result.context.child_execution_id"),
            ),
            (
                "steps.a.context.result.context.pending_callback",
                Some("context.result.context.pending_callback"),
            ),
            ("steps.each.0.context.command_id", Some("context.command_id")),
            ("steps.each.0.context.command_id.x", Some("context.command_id")),
            // Codex r7 #1: a distributed loop entry is `{status, context:
            // {status, command_id}}`; nothing else below it is defined on
            // either runtime.
            ("steps.each.0.context.result.reference", None),
            ("steps.each.0.context.result.reference.ref", None),
            ("steps.each.0.context.call_index", None),
            ("steps.each.0.context.error", None),
            ("steps.each.0.context.result.context.duration_ms", None),
            ("steps.each.0.status", None),
            ("steps.each.0.context.status", None),
            ("steps.a.context.result.reference", Some("context.result.reference")),
            ("steps.a.context.result.reference.ref", Some("context.result.reference")),
            (
                "steps.a.context.result.reference.meta.size",
                Some("context.result.reference"),
            ),
            // Only an async `kind: playbook` call's data omits `execution_id`.
            ("steps.a.context.result.context.data.execution_id", None),
            ("steps.a", None),
            ("steps.a.status", None),
            ("steps.a.context", None),
            ("steps.a.context.result.status", None),
            ("steps.a.context.result.context", None),
            ("steps.a.context.result.context.data.error", None),
            ("steps.a.context.result.context.data.duration_ms", None),
            ("steps.a.context.result.context.stdout", None),
            ("steps.a.context.result.context.exit_code", None),
            ("steps.each.1.context.status", None),
            ("steps.context.command_id", None),
            ("a.context.command_id", None),
            // Codex r8 #4: only a workflow step has an envelope; an index
            // reads a loop step's entry only, and nothing else below a loop
            // step's list is an envelope field.
            ("steps.unknown.context.command_id", None),
            ("steps.unknown.0.context.command_id", None),
            ("steps.normal.0.context.command_id", None),
            ("steps.normal.0.status", None),
            ("steps.normal.context.command_id", Some("context.command_id")),
            ("steps.each.context.command_id", None),
            ("steps.each.context.result.reference", None),
            ("steps.each.context.result.context.duration_ms", None),
        ] {
            let calls = AsyncCalls {
                workflow_steps: ["a", "each", "normal"].iter().map(|s| s.to_string()).collect(),
                loop_steps: HashSet::from(["each".to_string()]),
                ..AsyncCalls::default()
            };
            assert_eq!(
                omitted_envelope_field(reference, &calls).as_deref(),
                field,
                "{reference}"
            );
            assert_eq!(
                omitted_envelope_field(reference, &AsyncCalls::default()),
                None,
                "{reference}: no workflow step"
            );
        }

        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: s
  tool:
    kind: shell
    command: "{{ steps.a.context.command_id }} {{ steps.a.context.result.context.duration_ms }} {{ steps.a.status }} {{ steps.a.context.result.context.data.x }}"
  next:
    - step: s
      when: "{{ steps.a.context.call_index == 0 and steps.a.context.command_id and steps.a.context.result.context.stdout }}"
    - step: a
      when: "{{ steps.unknown.context.command_id or steps.normal.0.context.command_id or steps.each.context.command_id }}"
- step: a
  tool: { kind: noop }
- step: normal
  tool: { kind: noop }
- step: each
  loop: { in: "{{ [1] }}", iterator: i }
  tool: { kind: noop }
"#,
        )
        .unwrap();
        let names: HashSet<String> = ["a", "s", "normal", "each"].iter().map(|s| s.to_string()).collect();
        let got = alias_findings(&steps, &names);
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[0].tool.command", "steps.a.context.command_id"),
                ("workflow[0].tool.command", "steps.a.context.result.context.duration_ms"),
                ("workflow[0].next[0].when", "steps.a.context.call_index"),
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
        assert!(
            got[0]
                .message
                .contains("reads `context.command_id` of the server's `steps.<name>` envelope"),
            "{got:#?}"
        );
        assert!(got[0].message.contains("--runtime distributed"), "{got:#?}");
    }

    /// Codex r2 #1: an async `kind: playbook` call (no `return_result:
    /// true`) has data `{status, path, async}` locally; the worker's child
    /// `execution_id` (like the `ToolResult`'s `child_execution_id`) is
    /// server-only, so reading it is a finding.  Its deterministic fields,
    /// and the `execution_id` of any other step's data, are quiet.
    #[test]
    fn an_async_playbook_calls_execution_id_is_reported() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: call
  tool: { kind: playbook, path: child.yaml }
- step: off
  tool: { kind: playbook, path: child.yaml, return_result: false }
- step: sync
  tool: { kind: playbook, path: child.yaml, return_result: true }
- step: py
  tool: { kind: python, code: "result = {'execution_id': 1}" }
- step: s
  tool:
    kind: shell
    command: "{{ steps.call.context.result.context.data.execution_id }} {{ steps.off.context.result.context.data.execution_id }} {{ steps.off.context.result.context.child_execution_id }} {{ steps.sync.context.result.context.data.execution_id }} {{ steps.py.context.result.context.data.execution_id }} {{ steps.call.context.result.context.data.status }} {{ steps.call.context.result.context.data.path }} {{ steps.call.context.result.context.data.async }} {{ steps.call.context.result.reference.ref }}"
"#,
        )
        .unwrap();
        assert_eq!(
            async_playbook_calls(&steps).steps,
            ["call", "off"].iter().map(|s| s.to_string()).collect::<HashSet<_>>()
        );
        let names: HashSet<String> = steps.iter().map(|s| s["step"].as_str().unwrap().to_string()).collect();
        let got = alias_findings(&steps, &names);
        let quoted: Vec<&str> = got.iter().map(|f| f.message.split('`').nth(1).unwrap()).collect();
        assert_eq!(
            quoted,
            vec![
                "steps.call.context.result.context.data.execution_id",
                "steps.off.context.result.context.data.execution_id",
                "steps.off.context.result.context.child_execution_id",
                "steps.call.context.result.reference.ref",
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
        assert!(
            got[0]
                .message
                .contains("reads `context.result.context.data.execution_id`"),
            "{got:#?}"
        );
        assert!(got[3].message.contains("reads `context.result.reference`"), "{got:#?}");
    }

    /// Codex r2 #4: a bracket form whose quoted component is no dotted
    /// identifier (a step named `a.b`, `my-step`) is still a finding, but
    /// recommends renaming the step instead of a dotted rewrite (`steps.a.b`
    /// reads step `a`'s `b`).
    #[test]
    fn an_undotted_bracket_component_recommends_a_rename() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: a.b
- step: my-step
- step: s
  tool:
    kind: shell
    command: "{{ steps['a.b'].status }} {{ steps[\"my-step\"].context }} {{ steps['s']['context'] }} {{ a.b['data'] }}"
"#,
        )
        .unwrap();
        let names: HashSet<String> = steps.iter().map(|s| s["step"].as_str().unwrap().to_string()).collect();
        let got = alias_findings(&steps, &names);
        let by_ref: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.message.split('`').nth(1).unwrap(), f.message.as_str()))
            .collect();
        assert_eq!(by_ref.len(), 3, "{got:#?}");
        assert_eq!(by_ref[0].0, "steps['a.b'].status");
        assert!(by_ref[0].1.contains("`a.b` is no dotted identifier"), "{got:#?}");
        assert!(by_ref[0].1.contains("Rename the step"), "{got:#?}");
        assert!(!by_ref[0].1.contains("Write `"), "{got:#?}");
        assert_eq!(by_ref[1].0, "steps[\"my-step\"].context");
        assert!(by_ref[1].1.contains("`my-step` is no dotted identifier"), "{got:#?}");
        assert!(!by_ref[1].1.contains("Write `"), "{got:#?}");
        // A safe component keeps its dotted rewrite.
        assert_eq!(by_ref[2].0, "steps['s']['context']");
        assert!(by_ref[2].1.contains("Write `steps.s.context`"), "{got:#?}");
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
    }

    #[test]
    fn undotted_components_are_found() {
        assert_eq!(undotted_component("steps['a.b'].status"), Some("a.b"));
        assert_eq!(undotted_component("steps['ok']['x y']"), Some("x y"));
        assert_eq!(undotted_component("steps['ok']['_x1']"), None);
        assert_eq!(undotted_component("steps['1']"), Some("1"));
        assert_eq!(undotted_component("steps.a.b"), None);
    }

    #[test]
    fn identifiers_skip_string_literals_and_filters() {
        assert_eq!(
            identifiers(" steps.fetch.status == 'steps.x' and fetch.data.id | lower "),
            vec!["steps.fetch.status", "and", "fetch.data.id"]
        );
    }

    #[test]
    fn identifiers_fold_quoted_subscripts() {
        assert_eq!(
            identifiers(r#" steps["fetch"].status ~ fetch['data'].id ~ steps[ 'a' ]['b'] ~ xs[0].data ~ m[k] "#),
            vec!["steps.fetch.status", "fetch.data.id", "steps.a.b", "xs", "m", "k"]
        );
    }

    /// noetl/cli#131: the local runtime binds `steps.<name>` and
    /// `<step>.data` in dotted form, so only their bracket forms are
    /// findings, with or without a step named `steps`.
    #[test]
    fn only_bracket_form_result_aliases_are_reported() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: s
  tool:
    kind: shell
    command: "{{ steps['fetch'].status }} {{ fetch[\"data\"].id }} {{ steps.fetch.status }} {{ fetch.data.id }}"
  next:
    - step: s
      when: "{{ steps[\"fetch\"] and fetch['status'] and m['data'] and steps['fetch'].status and steps.s.context }}"
"#,
        )
        .unwrap();
        let refs = |names: &[&str]| -> Vec<(String, String)> {
            let names: HashSet<String> = names.iter().map(|s| s.to_string()).collect();
            alias_findings(&steps, &names)
                .into_iter()
                .map(|f| (f.path, f.message))
                .collect()
        };
        let quoted = |got: &[(String, String)]| -> Vec<(String, String)> {
            got.iter()
                .map(|(p, m)| (p.clone(), m.split('`').nth(1).unwrap().to_string()))
                .collect()
        };
        let pair = |p: &str, r: &str| (p.to_string(), r.to_string());
        let wanted = vec![
            pair("workflow[0].tool.command", "steps['fetch'].status"),
            pair("workflow[0].tool.command", "fetch[\"data\"].id"),
            pair("workflow[0].next[0].when", "steps[\"fetch\"]"),
        ];
        for names in [&["fetch", "s"][..], &["fetch", "s", "steps"][..]] {
            let got = refs(names);
            assert_eq!(quoted(&got), wanted, "{names:?}: {got:#?}");
            assert!(got[0].1.contains("Write `steps.fetch.status`"), "{got:#?}");
            assert!(got[1].1.contains("only in dotted form"), "{got:#?}");
            assert!(got[1].1.contains("Write `fetch.data.id`"), "{got:#?}");
        }
    }

    fn quoted(got: &[Finding]) -> Vec<&str> {
        got.iter().map(|f| f.message.split('`').nth(1).unwrap()).collect()
    }

    fn names_of(steps: &[Value]) -> HashSet<String> {
        steps.iter().map(|s| s["step"].as_str().unwrap().to_string()).collect()
    }

    /// Codex r3 #2: an indexed or unquoted subscript of the `steps`
    /// namespace ends the dotted reference, so the local renderer never
    /// resolves it: a finding with the dotted rewrite when every subscript
    /// is a literal index or a quoted identifier, without one for a computed
    /// subscript.  The quoted form keeps its own finding; dotted forms are
    /// quiet.
    #[test]
    fn indexed_and_unquoted_namespace_subscripts_are_reported() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: each
- step: a
- step: s
  tool:
    kind: shell
    command: "{{ steps.each[0].status }} {{ steps[name] }} {{ steps.a['x'] }} {{ steps.a[x].y }} {{ steps['a'][0] }} {{ steps.each [ 1 ] }} {{ steps.each.0.status }} {{ steps.a.status }} {{ xs[0].data }}"
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        assert_eq!(
            quoted(&got),
            vec![
                "steps.each[0].status",
                "steps[name]",
                "steps.a['x']",
                "steps.a[x].y",
                "steps['a'][0]",
                "steps.each [ 1 ]",
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
        assert!(got[0].message.contains("Write `steps.each.0.status`"), "{got:#?}");
        assert!(got[1].message.contains("computed subscript"), "{got:#?}");
        assert!(!got[1].message.contains("Write `"), "{got:#?}");
        assert!(got[2].message.contains("Write `steps.a.x`"), "{got:#?}");
        assert!(got[3].message.contains("computed subscript"), "{got:#?}");
        assert!(got[4].message.contains("Write `steps.a.0`"), "{got:#?}");
        assert!(got[5].message.contains("Write `steps.each.1`"), "{got:#?}");
    }

    #[test]
    fn subscript_tails_and_dotted_rewrites() {
        fn tail(expr: &str, at: usize) -> Option<&str> {
            subscript_tail(expr, at).map(move |end| &expr[..end])
        }
        assert_eq!(tail("steps.each[0].status == 1", 10), Some("steps.each[0].status"));
        assert_eq!(tail("steps[a[0]].x ", 5), Some("steps[a[0]].x"));
        assert_eq!(tail("steps['a]'][1]", 5), Some("steps['a]'][1]"));
        assert_eq!(tail("steps.a.b ", 9), None);
        assert_eq!(tail("steps[0", 5), Some("steps[0"));
        assert_eq!(
            dotted_rewrite("steps.each[0].status").as_deref(),
            Some("steps.each.0.status")
        );
        assert_eq!(dotted_rewrite("steps['a'][\"b\"]").as_deref(), Some("steps.a.b"));
        assert_eq!(dotted_rewrite("steps[name]"), None);
        assert_eq!(dotted_rewrite("steps['a.b']"), None);
        assert_eq!(dotted_rewrite("steps[-1]"), None);
    }

    /// Codex r3 #3: the local runtime binds no `steps.<name>` for a step
    /// whose name is no dotted identifier, so a dotted reference to one
    /// (`steps.my-step.status`, a subtraction on the server;
    /// `steps.1st.status`) recommends a rename; a dotted name of identifiers
    /// (`steps.a.b`: step `a`'s `b` on the server) and identifier names are
    /// quiet.
    #[test]
    fn a_dotted_reference_to_an_unsafe_step_name_recommends_a_rename() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: my-step
- step: my-step-two
- step: 1st
- step: a
- step: a.b
- step: s
  tool:
    kind: shell
    command: "{{ steps.my-step.status }} {{ steps.my-step-two.context }} {{ steps.1st.status }} {{ steps.a.b }} {{ steps.a.status }} {{ steps.my }}"
  next:
    - step: s
      when: "{{ steps.my-step.status == 'COMPLETED' }}"
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[5].tool.command", "steps.my-step"),
                ("workflow[5].tool.command", "steps.my-step-two"),
                ("workflow[5].tool.command", "steps.1st"),
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
        assert!(got.iter().all(|f| f.message.contains("Rename the step")), "{got:#?}");
        assert!(got[0].message.contains("`my-step` is no dotted identifier"), "{got:#?}");
    }

    /// Codex r3 #4: an async `kind: playbook` task of a tool pipeline (flat
    /// or nested, by label) has no child `execution_id` in the pipeline's
    /// envelope data (`steps.<pipe>.context.result.context.data.<label>`)
    /// or in its result (`<pipe>.<label>`, `<pipe>.data.<label>`, the
    /// flattened `<pipe>.execution_id`, a later task's `<label>`); a
    /// `return_result: true` task, a loop step and other fields are quiet.
    #[test]
    fn an_async_playbook_pipeline_tasks_execution_id_is_reported() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: pipe
  tool:
    - name: go
      kind: playbook
      path: child.yaml
    - sync: { kind: playbook, path: child.yaml, return_result: true }
    - nested: { kind: playbook, path: child.yaml }
    - name: echo
      kind: shell
      command: "{{ go.execution_id }} {{ go.data.execution_id }} {{ go.status }}"
- step: each
  loop: { in: "{{ [1] }}", iterator: i }
  tool: { kind: playbook, path: child.yaml }
- step: s
  tool:
    kind: shell
    command: "{{ steps.pipe.context.result.context.data.go.execution_id }} {{ steps.pipe.context.result.context.data.nested.execution_id }} {{ steps.pipe.context.result.context.data.sync.execution_id }} {{ steps.pipe.context.result.context.data.go.status }} {{ pipe.go.execution_id }} {{ pipe.data.nested.execution_id }} {{ pipe.execution_id }} {{ pipe.go.path }} {{ go.execution_id }} {{ each.execution_id }}"
"#,
        )
        .unwrap();
        let calls = async_playbook_calls(&steps);
        assert!(calls.steps.is_empty(), "{calls:?}");
        assert_eq!(
            calls.tasks,
            HashMap::from([(
                "pipe".to_string(),
                ["go", "nested"].iter().map(|s| s.to_string()).collect::<HashSet<_>>()
            )])
        );
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[0].tool[3].command", "go.execution_id"),
                ("workflow[0].tool[3].command", "go.data.execution_id"),
                (
                    "workflow[2].tool.command",
                    "steps.pipe.context.result.context.data.go.execution_id"
                ),
                (
                    "workflow[2].tool.command",
                    "steps.pipe.context.result.context.data.nested.execution_id"
                ),
                ("workflow[2].tool.command", "pipe.go.execution_id"),
                ("workflow[2].tool.command", "pipe.data.nested.execution_id"),
                ("workflow[2].tool.command", "pipe.execution_id"),
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
        assert!(
            got[2]
                .message
                .contains("reads `context.result.context.data.go.execution_id`"),
            "{got:#?}"
        );
        assert!(got[0].message.contains("child `execution_id` of an async"), "{got:#?}");
    }

    /// Codex r3 #1: an async call's result is its start payload `{status,
    /// path, async}` locally, the worker's minus the child `execution_id`:
    /// `<call>.execution_id` / `<call>.data.execution_id` are findings, its
    /// other fields and a `return_result: true` call's are not.
    #[test]
    fn an_async_playbook_calls_result_execution_id_is_reported() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: call
  tool: { kind: playbook, path: child.yaml }
- step: sync
  tool: { kind: playbook, path: child.yaml, return_result: true }
- step: s
  tool:
    kind: shell
    command: "{{ call.execution_id }} {{ call.data.execution_id }} {{ call.status }} {{ call.data.path }} {{ sync.execution_id }} {{ call['data'].execution_id }}"
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        assert_eq!(
            quoted(&got),
            vec![
                "call.execution_id",
                "call.data.execution_id",
                "call['data'].execution_id"
            ],
            "{got:#?}"
        );
        assert!(got[0].message.contains("child `execution_id` of an async"), "{got:#?}");
        assert!(got[1].message.contains("child `execution_id` of an async"), "{got:#?}");
        // The bracket form is reported as such.
        assert!(got[2].message.contains("Write `call.data.execution_id`"), "{got:#?}");
    }
    /// Codex r6 #1: in a `set:` evaluated after an async `kind: playbook`
    /// call completed, `output` is that call's result, so
    /// `output.execution_id` / `output.data.execution_id` read the child id
    /// the local result leaves out: the async step's own `set:`, an async
    /// pipeline task's `set:` (flat or nested) and a pipeline step's own
    /// `set:` through the task label.  Other `output` fields, a
    /// `return_result: true` call's `set:`, a non-async task's `set:` and a
    /// loop step's own `set:` (its `output` is the iteration list) are quiet.
    #[test]
    fn an_async_calls_output_execution_id_in_set_is_reported() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: call
  tool: { kind: playbook, path: child.yaml }
  set:
    ctx.child: "{{ output.execution_id }}"
    ctx.child2: "{{ output.data.execution_id }}"
    ctx.status: "{{ output.status }} {{ output.data.path }}"
- step: sync
  tool: { kind: playbook, path: child.yaml, return_result: true }
  set: { ctx.id: "{{ output.execution_id }}" }
- step: pipe
  tool:
    - name: go
      kind: playbook
      path: child.yaml
      set: { ctx.go: "{{ output.execution_id }} {{ output.status }}" }
    - nested:
        kind: playbook
        path: child.yaml
        set: { ctx.nested: "{{ output.data.execution_id }}" }
    - name: echo
      kind: shell
      command: echo
      set: { ctx.echo: "{{ output.execution_id }}" }
  set: { ctx.pipe: "{{ output.go.execution_id }} {{ output.echo.execution_id }}" }
- step: each
  loop: { in: "{{ [1] }}", iterator: i }
  tool: { kind: playbook, path: child.yaml }
  set: { ctx.each: "{{ output.execution_id }}" }
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[0].set.ctx.child", "output.execution_id"),
                ("workflow[0].set.ctx.child2", "output.data.execution_id"),
                ("workflow[2].tool[0].set.ctx.go", "output.execution_id"),
                ("workflow[2].tool[1].nested.set.ctx.nested", "output.data.execution_id"),
                ("workflow[2].set.ctx.pipe", "output.go.execution_id"),
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
        assert!(
            got.iter()
                .all(|f| f.message.contains("child `execution_id` of an async")),
            "{got:#?}"
        );
    }

    /// Codex r6 #2: a loop pipeline is not skipped wholesale: a later task's
    /// `{{ go.execution_id }}` reads an earlier async task's result in each
    /// iteration, so it is a finding; the loop step's envelope and result
    /// (`steps.lp...data.go.execution_id`, `lp.go.execution_id`, whose
    /// `steps.<name>` entries carry no data and whose result is the
    /// iteration list) stay unchecked.
    #[test]
    fn a_loop_pipelines_intra_pipeline_execution_id_is_reported() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: lp
  loop: { in: "{{ [1, 2] }}", iterator: i }
  tool:
    - name: go
      kind: playbook
      path: child.yaml
    - name: echo
      kind: shell
      command: "{{ go.execution_id }} {{ go.data.execution_id }} {{ go.status }}"
- step: s
  tool:
    kind: shell
    command: "{{ steps.lp.context.result.context.data.go.execution_id }} {{ lp.go.execution_id }} {{ lp.execution_id }} {{ go.execution_id }}"
"#,
        )
        .unwrap();
        let calls = async_playbook_calls(&steps);
        assert!(calls.steps.is_empty() && calls.tasks.is_empty(), "{calls:?}");
        assert_eq!(
            calls.loop_tasks,
            HashMap::from([("lp".to_string(), HashSet::from(["go".to_string()]))])
        );
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[0].tool[1].command", "go.execution_id"),
                ("workflow[0].tool[1].command", "go.data.execution_id"),
            ],
            "{got:#?}"
        );
    }

    /// Codex r7 #2, r13 #2: a pipeline's own async task label is bound only
    /// after that task ran and only while the task sequence runs: in a later
    /// task (its `input:` / `set:` included).  The step's `when:`, `args:`,
    /// `loop:`, an earlier task, the async task's own configuration and the
    /// step's post-pipeline `set:` / `next:` / `case:` (loop or not) are
    /// quiet.
    #[test]
    fn an_async_task_label_is_checked_only_after_the_task_ran() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: pipe
  when: "{{ go.execution_id }}"
  args: { a: "{{ go.execution_id }}" }
  tool:
    - name: first
      kind: shell
      command: "{{ go.execution_id }}"
    - name: go
      kind: playbook
      path: child.yaml
      input: { x: "{{ go.execution_id }}" }
      set: { ctx.own: "{{ go.execution_id }}" }
    - name: after
      kind: shell
      command: "{{ go.execution_id }}"
  set: { ctx.done: "{{ go.data.execution_id }}" }
- step: lp
  loop: { in: "{{ go.execution_id }}", iterator: i }
  tool:
    - name: go
      kind: playbook
      path: child.yaml
    - name: later
      kind: shell
      command: "{{ go.execution_id }}"
  set: { ctx.lp: "{{ go.data.execution_id }}" }
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[0].tool[2].command", "go.execution_id"),
                ("workflow[1].tool[1].command", "go.execution_id"),
            ],
            "{got:#?}"
        );

        let live = |i: usize, path: &str| live_at(&steps[i], &format!("workflow[{i}]"), path);
        let go = vec!["go".to_string()];
        let none: Vec<String> = Vec::new();
        assert_eq!(live(0, "workflow[0].when"), none);
        assert_eq!(live(0, "workflow[0].args.a"), none);
        assert_eq!(live(0, "workflow[0].tool[0].command"), none);
        assert_eq!(live(0, "workflow[0].tool[1].input.x"), none);
        assert_eq!(live(0, "workflow[0].tool[1].set.ctx.own"), none);
        assert_eq!(live(0, "workflow[0].tool[2].command"), go);
        assert_eq!(live(0, "workflow[0].set.ctx.done"), none);
        assert_eq!(live(1, "workflow[1].loop.in"), none);
        assert_eq!(live(1, "workflow[1].tool[1].command"), go);
        assert_eq!(live(1, "workflow[1].set.ctx.lp"), none);
    }

    /// The labels [`StepPositions::live_labels`] gives the leaf at `path`
    /// of `step` (based at `base`), sorted.
    fn live_at(step: &Value, base: &str, path: &str) -> Vec<String> {
        let mut leaves = Vec::new();
        strings(step, base, &mut leaves);
        let (_, text) = leaves
            .iter()
            .find(|(at, _)| at == path)
            .unwrap_or_else(|| panic!("no leaf at {path}: {leaves:?}"));
        let mut labels: Vec<String> = StepPositions::new(step).live_labels(text).into_iter().collect();
        labels.sort();
        labels
    }

    /// Whether the leaf at `path` of `step` (based at `base`) is a guard.
    fn guard_at(step: &Value, base: &str, path: &str) -> bool {
        let mut leaves = Vec::new();
        strings(step, base, &mut leaves);
        let (_, text) = leaves
            .iter()
            .find(|(at, _)| at == path)
            .unwrap_or_else(|| panic!("no leaf at {path}: {leaves:?}"));
        StepPositions::new(step).is_guard(text)
    }

    /// Codex r7 #3: the server flattens a pipeline's `{label: result}` map
    /// only when every result is an object, so the flat
    /// `<pipe>.execution_id` / `<pipe>.data.execution_id` (also as
    /// `output.execution_id` in the step's `set:`) is a finding only when no
    /// task's result is never an object (a `kind: noop` with a literal scalar
    /// `result:`, named or not); the labelled forms stay findings.
    #[test]
    fn a_flat_execution_id_needs_a_flattenable_pipeline() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: mixed
  tool:
    - name: go
      kind: playbook
      path: child.yaml
    - name: mark
      kind: noop
      result: done
  set: { ctx.id: "{{ output.execution_id }}", ctx.go: "{{ output.go.execution_id }}" }
- step: unnamed
  tool:
    - name: go
      kind: playbook
      path: child.yaml
    - kind: noop
      result: 3
- step: objs
  tool:
    - name: go
      kind: playbook
      path: child.yaml
    - name: mark
      kind: noop
      result: { ok: true }
  set: { ctx.id: "{{ output.execution_id }}" }
- step: tmpl
  tool:
    - name: go
      kind: playbook
      path: child.yaml
    - mark: { kind: noop, result: "{{ workload.x }}" }
- step: s
  tool:
    kind: shell
    command: "{{ mixed.execution_id }} {{ mixed.data.execution_id }} {{ unnamed.execution_id }} {{ mixed.go.execution_id }} {{ mixed.data.go.execution_id }} {{ objs.execution_id }} {{ objs.data.execution_id }} {{ tmpl.execution_id }}"
"#,
        )
        .unwrap();
        let calls = async_playbook_calls(&steps);
        assert_eq!(
            calls.unflattened,
            HashSet::from(["mixed".to_string(), "unnamed".to_string()]),
            "{calls:?}"
        );
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[0].set.ctx.go", "output.go.execution_id"),
                ("workflow[2].set.ctx.id", "output.execution_id"),
                ("workflow[4].tool.command", "mixed.go.execution_id"),
                ("workflow[4].tool.command", "mixed.data.go.execution_id"),
                ("workflow[4].tool.command", "objs.execution_id"),
                ("workflow[4].tool.command", "objs.data.execution_id"),
                ("workflow[4].tool.command", "tmpl.execution_id"),
            ],
            "{got:#?}"
        );
    }

    #[test]
    fn never_object_results_are_literal_noop_scalars() {
        let spec = |yaml: &str| serde_yaml::from_str::<Value>(yaml).unwrap();
        assert!(never_object_result(&spec("{ kind: noop, result: done }")));
        assert!(never_object_result(&spec("{ kind: noop, result: 1 }")));
        assert!(never_object_result(&spec("{ kind: noop, result: false }")));
        assert!(never_object_result(&spec("{ kind: noop, result: [1, 2] }")));
        assert!(!never_object_result(&spec("{ kind: noop }")));
        assert!(!never_object_result(&spec("{ kind: noop, result: ~ }")));
        assert!(!never_object_result(&spec("{ kind: noop, result: { a: 1 } }")));
        assert!(!never_object_result(&spec("{ kind: noop, result: \"{{ x }}\" }")));
        assert!(!never_object_result(&spec("{ kind: noop, result: '{\"a\": 1}' }")));
        assert!(!never_object_result(&spec("{ kind: shell, result: done }")));
        // Codex r8 #2: rendered null, so the noop returns its default object.
        assert!(!never_object_result(&spec("{ kind: noop, result: \"\" }")));
        assert!(!never_object_result(&spec("{ kind: noop, result: \"  \" }")));
        assert!(!never_object_result(&spec("{ kind: noop, result: \"null\" }")));
        assert!(!never_object_result(&spec("{ kind: noop, result: \" None \" }")));
        assert!(never_object_result(&spec("{ kind: noop, result: \"nil\" }")));
    }

    /// Codex r8 #2: a noop whose `result:` renders as null returns its
    /// default object, so the pipeline map is all objects and flattened: the
    /// flat `<pipe>.execution_id` stays a finding.
    #[test]
    fn a_null_rendering_noop_result_keeps_the_pipeline_flattenable() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: blank
  tool:
    - name: go
      kind: playbook
      path: child.yaml
    - name: mark
      kind: noop
      result: ""
- step: nulled
  tool:
    - name: go
      kind: playbook
      path: child.yaml
    - mark: { kind: noop, result: "None" }
- step: s
  tool:
    kind: shell
    command: "{{ blank.execution_id }} {{ nulled.data.execution_id }}"
"#,
        )
        .unwrap();
        let calls = async_playbook_calls(&steps);
        assert!(calls.unflattened.is_empty(), "{calls:?}");
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[2].tool.command", "blank.execution_id"),
                ("workflow[2].tool.command", "nulled.data.execution_id"),
            ],
            "{got:#?}"
        );
    }

    /// Codex r8 #3: a reused pipeline label holds the LAST task's result
    /// under it, so whether it is an async call (and whether it is never an
    /// object) follows task order, also inside the pipeline.
    #[test]
    fn a_reused_task_label_follows_the_last_task() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: redone
  tool:
    - name: go
      kind: playbook
      path: child.yaml
    - name: go
      kind: shell
      command: "{{ go.execution_id }}"
    - name: after
      kind: shell
      command: "{{ go.execution_id }}"
- step: async_last
  tool:
    - name: go
      kind: noop
      result: done
    - name: go
      kind: playbook
      path: child.yaml
    - name: after
      kind: shell
      command: "{{ go.execution_id }}"
- step: s
  tool:
    kind: shell
    command: "{{ redone.go.execution_id }} {{ redone.execution_id }} {{ async_last.go.execution_id }} {{ async_last.execution_id }}"
"#,
        )
        .unwrap();
        let calls = async_playbook_calls(&steps);
        assert_eq!(
            calls.tasks,
            HashMap::from([("async_last".to_string(), HashSet::from(["go".to_string()]))]),
            "{calls:?}"
        );
        // `async_last`'s first `go` (a scalar noop) is replaced by the async
        // call, so its map is all objects and flattened.
        assert!(calls.unflattened.is_empty(), "{calls:?}");
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                // The async `go` ran, then `redone`'s shell `go` replaced it.
                ("workflow[0].tool[1].command", "go.execution_id"),
                ("workflow[1].tool[2].command", "go.execution_id"),
                ("workflow[2].tool.command", "async_last.go.execution_id"),
                ("workflow[2].tool.command", "async_last.execution_id"),
            ],
            "{got:#?}"
        );
    }

    /// Codex r12 #2: a non-loop pipeline's async task with an empty label is
    /// tracked, so the flattened `<pipe>.execution_id` and the step's
    /// `output.execution_id` are reported when every final task value is an
    /// object.
    #[test]
    fn an_empty_labelled_async_pipeline_task_is_tracked() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: pipe
  tool:
    - name: ""
      kind: playbook
      path: child.yaml
  set: { ctx.id: "{{ output.execution_id }}" }
- step: s
  tool:
    kind: shell
    command: "{{ pipe.execution_id }}"
"#,
        )
        .unwrap();
        let calls = async_playbook_calls(&steps);
        assert_eq!(
            calls.tasks,
            HashMap::from([("pipe".to_string(), HashSet::from([String::new()]))]),
            "{calls:?}"
        );
        assert!(calls.unflattened.is_empty(), "{calls:?}");
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[0].set.ctx.id", "output.execution_id"),
                ("workflow[1].tool.command", "pipe.execution_id"),
            ],
            "{got:#?}"
        );
    }

    /// Codex r13 #1: plain templates bind the envelope's data by object keys
    /// only (a loop step's entries by index), so an indexed subscript inside
    /// the data recommends no dotted rewrite but a `when:` guard or a loop,
    /// and a dotted index below a non-loop step's data is a finding in a
    /// plain template, not in a `when:` guard; a loop entry's index is quiet.
    #[test]
    fn an_index_inside_envelope_data_recommends_a_guard() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: fetch
  tool: { kind: noop }
- step: each
  loop: { in: "{{ [1] }}", iterator: i }
  tool: { kind: noop }
- step: s
  tool:
    kind: shell
    command: "{{ steps.fetch.context.result.context.data.items[0].id }} {{ steps.fetch.context.result.context.data.items.0.id }} {{ steps.each.0.status }} {{ steps.each[1].status }}"
  next:
    - step: fetch
      when: "{{ steps.fetch.context.result.context.data.items.1.id == 1 and steps.fetch.context.result.context.data.items[2].id }}"
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                (
                    "workflow[2].tool.command",
                    "steps.fetch.context.result.context.data.items[0].id"
                ),
                (
                    "workflow[2].tool.command",
                    "steps.fetch.context.result.context.data.items.0.id"
                ),
                ("workflow[2].tool.command", "steps.each[1].status"),
                (
                    "workflow[2].next[0].when",
                    "steps.fetch.context.result.context.data.items[2].id"
                ),
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
        for i in [0, 1, 3] {
            assert!(got[i].message.contains("in a `when:` guard"), "{got:#?}");
            assert!(!got[i].message.contains("Write `"), "{got:#?}");
        }
        assert!(got[2].message.contains("Write `steps.each.1.status`"), "{got:#?}");
    }

    /// Codex r13 #2: a flat pipeline task without `name` has the empty
    /// label, so its own `set:` sees `output` as the async call's result.
    #[test]
    fn an_unnamed_flat_async_tasks_output_execution_id_is_reported() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: pipe
  tool:
    - kind: playbook
      path: child.yaml
      set: { ctx.id: "{{ output.execution_id }}" }
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![("workflow[0].tool[0].set.ctx.id", "output.execution_id")],
            "{got:#?}"
        );
    }

    /// Codex r13 #1 (round 14): a guard is found by its DSL position (the
    /// step's `when:`, a `next:` target's or arc's `when:`, a legacy
    /// `case:` entry's and its routes' `when:`), not by a path segment named
    /// `when`: a tool field below a map key named `when` (`tool.args.when`,
    /// `tool.result.when`, a pipeline task's `input.when`) is a plain
    /// template, so an indexed read of the envelope data there is a
    /// finding, while the same read in a real guard is quiet.
    #[test]
    fn a_guard_is_found_by_its_dsl_position_not_its_key() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: fetch
  tool: { kind: noop }
- step: s
  when: "{{ steps.fetch.context.result.context.data.items.0.id }}"
  tool:
    kind: noop
    args: { when: "{{ steps.fetch.context.result.context.data.items.1.id }}" }
    result: { when: "{{ steps.fetch.context.result.context.data.items.2.id }}" }
  next:
    - step: fetch
      when: "{{ steps.fetch.context.result.context.data.items.3.id }}"
      args: { when: "{{ steps.fetch.context.result.context.data.items.4.id }}" }
- step: r
  tool:
    - name: t
      kind: noop
      input: { when: "{{ steps.fetch.context.result.context.data.items.5.id }}" }
  next:
    spec: { mode: exclusive }
    arcs:
      - step: fetch
        when: "{{ steps.fetch.context.result.context.data.items.6.id }}"
        set: { when: "{{ steps.fetch.context.result.context.data.items.7.id }}" }
- step: c
  tool: { kind: noop }
  case:
    - when: "{{ steps.fetch.context.result.context.data.items.8.id }}"
      then:
        - when: "{{ steps.fetch.context.result.context.data.items.9.id }}"
          then:
            - step: fetch
              when: "{{ steps.fetch.context.result.context.data.items.10.id }}"
        - next:
            - step: fetch
              when: "{{ steps.fetch.context.result.context.data.items.11.id }}"
      else:
        - step: fetch
          when: "{{ steps.fetch.context.result.context.data.items.12.id }}"
          args: { when: "{{ steps.fetch.context.result.context.data.items.13.id }}" }
    - rhai: "true"
      then:
        next:
          step: fetch
          when: "{{ steps.fetch.context.result.context.data.items.14.id }}"
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<&str> = got.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            at,
            vec![
                "workflow[1].tool.args.when",
                "workflow[1].tool.result.when",
                "workflow[1].next[0].args.when",
                "workflow[2].tool[0].input.when",
                "workflow[2].next.arcs[0].set.when",
                "workflow[3].case[0].else[0].args.when",
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.message.contains("in a `when:` guard")), "{got:#?}");

        // Each real guard position, and each `when`-named key that is none.
        for (i, path, guard) in [
            (1, "workflow[1].when", true),
            (1, "workflow[1].tool.args.when", false),
            (1, "workflow[1].tool.result.when", false),
            (1, "workflow[1].next[0].when", true),
            (1, "workflow[1].next[0].args.when", false),
            (2, "workflow[2].tool[0].input.when", false),
            (2, "workflow[2].next.arcs[0].when", true),
            (2, "workflow[2].next.arcs[0].set.when", false),
            (3, "workflow[3].case[0].when", true),
            (3, "workflow[3].case[0].then[0].when", true),
            (3, "workflow[3].case[0].then[0].then[0].when", true),
            (3, "workflow[3].case[0].then[1].next[0].when", true),
            (3, "workflow[3].case[0].else[0].when", true),
            (3, "workflow[3].case[0].else[0].args.when", false),
            (3, "workflow[3].case[1].then.next.when", true),
        ] {
            assert_eq!(guard_at(&steps[i], &format!("workflow[{i}]"), path), guard, "{path}");
        }
    }

    /// Codex r13 #2 (round 14): an async task label is live only in the
    /// later tasks of its pipeline.  After the task sequence ends (the
    /// step's `set:`, `next:` guard and arc `set:`, `case:`), and in other
    /// steps, the name is whatever workflow / workload variable it is on
    /// both runtimes: quiet.  `<pipe>.<label>.execution_id` stays a finding
    /// there.
    #[test]
    fn an_async_task_label_expires_when_the_pipeline_ends() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: pipe
  tool:
    - name: child
      kind: playbook
      path: child.yaml
    - name: later
      kind: shell
      command: "{{ child.execution_id }}"
  set: { ctx.a: "{{ child.execution_id }}", ctx.b: "{{ pipe.child.execution_id }}" }
  next:
    spec: { mode: exclusive }
    arcs:
      - step: other
        when: "{{ child.execution_id }}"
        set: { ctx.c: "{{ child.data.execution_id }}" }
  case:
    - when: "{{ child.execution_id }}"
      then: [{ step: other }]
- step: other
  tool: { kind: shell, command: "{{ child.execution_id }}" }
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[0].tool[1].command", "child.execution_id"),
                ("workflow[0].set.ctx.b", "pipe.child.execution_id"),
            ],
            "{got:#?}"
        );
        let child = vec!["child".to_string()];
        let none: Vec<String> = Vec::new();
        let live = |path: &str| live_at(&steps[0], "workflow[0]", path);
        assert_eq!(live("workflow[0].tool[1].command"), child);
        assert_eq!(live("workflow[0].set.ctx.a"), none);
        assert_eq!(live("workflow[0].next.arcs[0].when"), none);
        assert_eq!(live("workflow[0].next.arcs[0].set.ctx.c"), none);
        assert_eq!(live("workflow[0].case[0].when"), none);
    }

    /// Codex r13 #3 (round 14): a later task's `input:` key binds over an
    /// async label of the same name (`bind_task_input` before the task's
    /// tool fields and `set:` render), so `<label>.execution_id` there reads
    /// the input: quiet.  Inside that `input:` block's own values (rendered
    /// before any key is bound) the label is still live: a finding, as in a
    /// task without such an input, flat or nested, and as with `args:` when
    /// there is no `input:`.  A task's `set:` key named like the label
    /// rebinds it for the later tasks (`run_pipeline` applies `set:` after
    /// binding the label).
    #[test]
    fn a_task_input_key_shadows_an_async_label() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: pipe
  tool:
    - name: child
      kind: playbook
      path: child.yaml
    - name: shadowed
      kind: shell
      input: { child: { execution_id: "x" }, note: "{{ child.execution_id }}" }
      command: "{{ child.execution_id }}"
      set: { ctx.a: "{{ child.data.execution_id }}" }
    - nested:
        kind: shell
        args: { child: "x" }
        command: "{{ child.data.execution_id }}"
    - name: plain
      kind: shell
      input: { other: "y" }
      command: "{{ child.data.execution_id }}"
      set: { ctx.b: "{{ child.execution_id }}" }
    - name: reset
      kind: noop
      set: { child: "{{ other }}" }
    - name: after_reset
      kind: shell
      command: "{{ child.execution_id }}"
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[0].tool[1].input.note", "child.execution_id"),
                ("workflow[0].tool[3].command", "child.data.execution_id"),
            ],
            "{got:#?}"
        );
        let child = vec!["child".to_string()];
        let none: Vec<String> = Vec::new();
        let live = |path: &str| live_at(&steps[0], "workflow[0]", path);
        assert_eq!(live("workflow[0].tool[1].input.note"), child);
        assert_eq!(live("workflow[0].tool[1].command"), none);
        assert_eq!(live("workflow[0].tool[1].set.ctx.a"), none);
        assert_eq!(live("workflow[0].tool[2].nested.command"), none);
        assert_eq!(live("workflow[0].tool[3].command"), child);
        assert_eq!(live("workflow[0].tool[3].set.ctx.b"), child);
        // A task's `set:` renders before it is applied; its `child` key
        // rebinds the label for the later tasks.
        assert_eq!(live("workflow[0].tool[4].set.child"), child);
        assert_eq!(live("workflow[0].tool[5].command"), none);
    }

    /// Codex r14 (round 15): a task's `set:` key rebinds a name for the later
    /// tasks, but when its value copies an async result live where the
    /// `set:` renders (the async task's own `output`, a live label, the key
    /// itself) the name holds that result: it stays (or becomes) live.  Only
    /// a value naming none of them (a literal, `{{ other }}`) drops it.
    #[test]
    fn a_set_key_copying_an_async_result_stays_live() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: pipe
  tool:
    - name: child
      kind: playbook
      path: child.yaml
      set: { child: "{{ output }}", copy: "{{ output.data }}" }
    - name: a
      kind: shell
      command: "{{ child.execution_id }} {{ copy.execution_id }}"
    - name: self_copy
      kind: noop
      set: { child: "{{ child }}" }
    - name: b
      kind: shell
      command: "{{ child.data.execution_id }}"
    - name: other_copy
      kind: noop
      set: { child: "{{ copy | default({}) }}" }
    - name: c
      kind: shell
      command: "{{ copy.data.execution_id }}"
    - name: sync
      kind: noop
      set: { child: "{{ other }}", copy: "literal" }
    - name: d
      kind: shell
      command: "{{ child.execution_id }} {{ copy.execution_id }}"
    - name: sync_output
      kind: shell
      command: "true"
      set: { child: "{{ output }}" }
    - name: e
      kind: shell
      command: "{{ child.data.execution_id }}"
"#,
        )
        .unwrap();
        let both = vec!["child".to_string(), "copy".to_string()];
        let none: Vec<String> = Vec::new();
        let live = |path: &str| live_at(&steps[0], "workflow[0]", path);
        // `output` of the async task itself: both keys hold its result.
        assert_eq!(live("workflow[0].tool[1].command"), both);
        // The key copying itself while live.
        assert_eq!(live("workflow[0].tool[3].command"), both);
        // The key copying another live name.
        assert_eq!(live("workflow[0].tool[5].command"), both);
        // A value naming no live async result drops the key.
        assert_eq!(live("workflow[0].tool[7].command"), none);
        // `output` of a non-async task copies nothing.
        assert_eq!(live("workflow[0].tool[9].command"), none);
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<&str> = got.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            at,
            vec![
                "workflow[0].tool[1].command",
                "workflow[0].tool[1].command",
                "workflow[0].tool[3].command",
                "workflow[0].tool[5].command",
            ],
            "{got:#?}"
        );
    }

    /// Codex r14 (round 15): an `input:` key whose value copies a live async
    /// label holds that result in the rest of the task (its tool fields and
    /// `set:`), so the name stays live there; an `input:` value naming no
    /// live label shadows it (quiet).  Either way the scope ends with the
    /// task.
    #[test]
    fn an_input_key_copying_an_async_label_stays_live() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: pipe
  tool:
    - name: child
      kind: playbook
      path: child.yaml
    - name: copied
      kind: shell
      input: { child: "{{ child }}", alias: "{{ child.data }}" }
      command: "{{ child.execution_id }}"
      set: { ctx.a: "{{ alias.execution_id }}" }
    - name: shadowed
      kind: shell
      input: { child: "{{ other }}", alias: "x" }
      command: "{{ child.data.execution_id }} {{ alias.execution_id }}"
    - name: after
      kind: shell
      command: "{{ alias.execution_id }}"
"#,
        )
        .unwrap();
        let alias_child = vec!["alias".to_string(), "child".to_string()];
        let child = vec!["child".to_string()];
        let none: Vec<String> = Vec::new();
        let live = |path: &str| live_at(&steps[0], "workflow[0]", path);
        assert_eq!(live("workflow[0].tool[1].input.child"), child);
        assert_eq!(live("workflow[0].tool[1].command"), alias_child);
        assert_eq!(live("workflow[0].tool[1].set.ctx.a"), alias_child);
        assert_eq!(live("workflow[0].tool[2].command"), none);
        assert_eq!(live("workflow[0].tool[3].command"), child);
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[0].tool[1].command", "child.execution_id"),
                ("workflow[0].tool[1].set.ctx.a", "alias.execution_id"),
            ],
            "{got:#?}"
        );
    }

    /// Codex r15 #2 (round 16): a copied async result keeps its path.  An
    /// `input:` or `set:` value holding it below a container key
    /// (`{wrapped: {child: "{{ child }}"}}`, a list item) makes that path
    /// live, not the key, so `wrapped.child.execution_id` warns and
    /// `wrapped.execution_id` does not; copying a container holding a live
    /// path (`{{ wrapped }}`) carries the path below the new key.  A value
    /// copying a field of the result (`{{ child.execution_id }}`) holds no
    /// async result, so its key is not live.
    #[test]
    fn a_copied_async_result_keeps_its_path() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: pipe
  tool:
    - name: child
      kind: playbook
      path: child.yaml
    - name: wrap
      kind: shell
      input: { wrapped: { child: "{{ child }}" }, note: "{{ child.execution_id }}" }
      command: "{{ wrapped.child.execution_id }} {{ wrapped.execution_id }} {{ note.execution_id }}"
      set: { box: "{{ wrapped }}", list: ["{{ child.data }}"], id: "{{ child.execution_id }}" }
    - name: later
      kind: shell
      command: "{{ box.child.data.execution_id }} {{ box.execution_id }} {{ list.0.execution_id }} {{ id.execution_id }}"
"#,
        )
        .unwrap();
        let live = |path: &str| live_at(&steps[0], "workflow[0]", path);
        assert_eq!(
            live("workflow[0].tool[1].command"),
            vec!["child".to_string(), "wrapped.child".to_string()]
        );
        assert_eq!(
            live("workflow[0].tool[2].command"),
            vec!["box.child".to_string(), "child".to_string(), "list.0".to_string()]
        );
        let got = alias_findings(&steps, &names_of(&steps));
        let at: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.path.as_str(), f.message.split('`').nth(1).unwrap()))
            .collect();
        assert_eq!(
            at,
            vec![
                ("workflow[0].tool[1].input.note", "child.execution_id"),
                ("workflow[0].tool[1].command", "wrapped.child.execution_id"),
                ("workflow[0].tool[2].command", "box.child.data.execution_id"),
                ("workflow[0].tool[2].command", "list.0.execution_id"),
            ],
            "{got:#?}"
        );
    }
}
