//! Template-reference scanning shared by the guard checks ([`super::guards`]):
//! the string leaves of a step, the expressions in a text (`{{ }}` bodies
//! and `{% %}` statement operands) and the dotted references in an
//! expression.
//!
//! The local runtime binds the server's result aliases (noetl/cli#131):
//! `<name>.data` (orchestrate-core `build_context`'s synthetic alias) and the
//! `steps.<name>` namespace (the stored worker envelope, `{status, context:
//! {result: {status, context: {status, data, ...}}}}`).  The minijinja
//! renderer reads them as nested objects (noetl/cli#130), so a bracket form
//! (`steps['fetch'].status`, `fetch['data'].id`), an index
//! (`steps.each[0].status`, `...data.items[0]`) or a computed subscript
//! (`steps[name]`) resolves as on the server, and is checked like the dotted
//! path it reads.  Not in a `when:` guard ([`guard_leaves`]): the local
//! condition evaluator reads the aliases by dotted keys only, so there each
//! such form stays a `local_runtime` finding, refused by `--strict`, with
//! its dotted rewrite if it has one.  Also a finding everywhere: a
//! `steps.<name>` reference to a field the local envelope
//! leaves out ([`omitted_envelope_field`]: `context.command_id`,
//! `context.call_index`, the stored-result `context.result.reference`, the
//! tool's `duration_ms`, an async `kind: playbook` call's `execution_id`,
//! ...), also inside a pipeline task's data, and a step-result reference to
//! an async call's `execution_id` (`<call>.execution_id`,
//! [`async_result_field`]; the flattened `<pipe>.execution_id` only when the
//! server can flatten the pipeline map).  Inside a step that contains an
//! async call ([`has_async_call`]), every reference with a path component
//! named `execution_id` is one, conservatively: the local runtime does not
//! track where the async result is copied (owner decision, round 17).  So is
//! a reference to a step whose name is no dotted identifier, dotted
//! (`steps.my-step.status`) or bracketed (`steps['my-step']`,
//! `steps['a.b']`): the local runtime binds no `steps.<name>` for such a
//! step, so the finding recommends renaming it.  A step named
//! `<other>.data` is one too ([`colliding_name_findings`]): locally its own
//! fields win over `<other>`'s alias.

use std::collections::{HashMap, HashSet};

use serde_yaml::Value;

use super::{Finding, RULE_LOCAL_RUNTIME};

/// Every `steps.<name>` reference to an omitted envelope field
/// ([`omitted_envelope_field`]), also through a bracket form or a literal
/// index (`steps['a'].context.command_id`, `steps.each[0].context.command_id`),
/// every bracket-form result alias and indexed or computed `steps` subscript
/// in a guard,
/// every result reference to an async `kind: playbook` call's child
/// `execution_id` ([`async_result_field`]) and every reference to a step
/// whose name is no dotted identifier (`steps.my-step.status`,
/// `steps['my-step']`) inside an expression ([`expressions`]: `{{ }}` and
/// `{% %}` operands) of each workflow step, once per step and reference; in
/// a step that contains an async call ([`has_async_call`]), every reference
/// to a path component named `execution_id` instead, whatever its head.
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
        let guards = guard_leaves(step);
        // Conservative (owner decision, round 17): no value-flow tracking.
        let async_step = has_async_call(step);
        for (path, text) in leaves {
            let guard = guards.contains(&leaf_addr(text));
            for (expr, locals) in expressions(text) {
                let mut report = |message: String| {
                    out.push(Finding {
                        rule: RULE_LOCAL_RUNTIME,
                        step: Some(label.to_string()),
                        path: path.clone(),
                        message,
                    })
                };
                let mut flagged = false;
                for (folded, raw) in references(expr) {
                    if async_step && reads_execution_id_segment(&folded) {
                        flagged = true;
                        if seen.insert(raw.to_string()) {
                            report(async_step_message(raw));
                        }
                        continue;
                    }
                    if is_local(&folded, &locals) {
                        continue;
                    }
                    let found = reference_finding(expr, &folded, raw, step_names, &async_calls, guard, &mut seen);
                    if let Some(found) = found {
                        report(found);
                    }
                }
                // A segment the dotted references do not reach
                // (`rows[0].execution_id`, `f(x)['execution_id']`): the
                // whole expression is shown.
                if async_step && !flagged && expression_reads_execution_id(expr) {
                    let shown = expr.trim();
                    if seen.insert(shown.to_string()) {
                        report(async_step_message(shown));
                    }
                }
            }
        }
    }
    out
}

/// The finding message for an `execution_id` read in a step with an async
/// `kind: playbook` call ([`has_async_call`]).
fn async_step_message(shown: &str) -> String {
    format!(
        "`{shown}` may read the child `execution_id` of an async `kind: playbook` call, which only the server \
         has (the local child runs in-process). `--strict` warns on every `execution_id` read in a step with \
         an async call: the local runtime does not track where the async result is copied. Run it with \
         `--runtime distributed`"
    )
}

/// Whether a workflow step contains an async `kind: playbook` call: its own
/// `tool:`, or any task of its `tool: [...]` pipeline, in a loop or not.
fn has_async_call(step: &Value) -> bool {
    match step.get("tool") {
        Some(Value::Sequence(items)) => items.iter().any(|item| is_async_call(task_spec(item))),
        Some(tool) => is_async_call(tool),
        None => false,
    }
}

/// Whether a folded dotted reference ([`references`]) has a component named
/// `execution_id` below its head (`a.b.execution_id`, `x.0.execution_id`,
/// `x['execution_id']`).  A bare `execution_id` (the current execution's
/// id) is not one.
fn reads_execution_id_segment(folded: &str) -> bool {
    folded.split('.').skip(1).any(|part| part == "execution_id")
}

/// Whether an expression reads a path component named `execution_id`
/// anywhere, also after a subscript or call (`rows[0].execution_id`,
/// `x[0]['execution_id']`): an `execution_id` name right after a `.`, or a
/// quoted `'execution_id'` as a whole `[...]` subscript, outside string
/// literals otherwise.
fn expression_reads_execution_id(expr: &str) -> bool {
    const NAME: &str = "execution_id";
    let bytes = expr.as_bytes();
    let before = |at: usize| expr[..at].trim_end().as_bytes().last().copied();
    let after = |at: usize| expr[at..].trim_start().as_bytes().first().copied();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\'' || c == b'"' {
            let Some(len) = expr[i + 1..].find(c as char) else {
                return false;
            };
            let end = i + 1 + len;
            if expr.get(i + 1..end) == Some(NAME) && before(i) == Some(b'[') && after(end + 1) == Some(b']') {
                return true;
            }
            i = end + 1;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if expr.get(start..i) == Some(NAME) && before(start) == Some(b'.') {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

/// The finding message for one reference ([`references`]: `folded` from
/// `raw`, a slice of `expr`) in a step, if it is one and was not reported
/// for this step yet (`seen`).  `guard`: the reference is in a guard
/// ([`guard_leaves`]), which the local condition evaluator reads by dotted
/// keys only, not minijinja.
fn reference_finding(
    expr: &str,
    folded: &str,
    raw: &str,
    step_names: &HashSet<String>,
    async_calls: &AsyncCalls,
    guard: bool,
    seen: &mut HashSet<String>,
) -> Option<String> {
    let offset = raw.as_ptr() as usize - expr.as_ptr() as usize;
    // `steps['my-step']`, `steps['a.b']`: the local runtime binds no
    // `steps.<name>` for a step whose name is no dotted identifier (codex
    // r2 #4, r3 #3), while the server's `steps` map has it.
    if let Some(name) = namespace_subscript(raw).filter(|name| !is_identifier(name)) {
        if !seen.insert(raw.to_string()) {
            return None;
        }
        return Some(format!(
            "`{raw}`: `{name}` is no dotted identifier, so the local runtime binds no `steps.<name>` envelope \
             for that step, and this subscript stays undefined locally. Rename the step (letters, digits and \
             `_`), or run it with `--runtime distributed`"
        ));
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
    // An index or computed subscript ends the dotted reference
    // (`steps.each[0].context.command_id`); minijinja resolves it as on the
    // server (noetl/cli#130), so it is checked as the dotted path it reads
    // when every subscript is a literal, else as the reference before it
    // (codex r8 #1) and the path after it (below).
    let namespace = folded == "steps" || folded.starts_with("steps.");
    let tail = subscript_tail(expr, offset + raw.len()).filter(|_| namespace);
    // A guard is read by the local condition evaluator, by dotted keys only
    // (codex r3 #2), not by minijinja: there an indexed or computed
    // subscript of the namespace, or a bracket-form result alias, stays
    // unresolved.
    let guard_shown = match tail {
        Some(end) if guard => Some(expr[offset..end].trim()),
        None if guard && raw != folded && is_result_alias(folded, step_names) => Some(raw),
        _ => None,
    };
    if let Some(shown) = guard_shown {
        if !seen.insert(shown.to_string()) {
            return None;
        }
        let dotted = match tail {
            Some(_) => dotted_rewrite(shown),
            None => folded.split('.').all(is_identifier).then(|| folded.to_string()),
        };
        return Some(guard_subscript_message(shown, dotted));
    }
    let rewritten = tail.and_then(|end| {
        let shown = expr[offset..end].trim();
        dotted_rewrite(shown).map(|path| (shown, path))
    });
    let computed = match rewritten {
        None => tail.map(|end| expr[offset..end].trim()),
        Some(_) => None,
    };
    let (mut shown, path) = rewritten.unwrap_or_else(|| (raw, folded.to_string()));
    let mut omitted = omitted_envelope_field(&path, async_calls);
    // The path after a computed subscript (`steps[target].context.command_id`)
    // is checked too, conservatively (codex r9 #2).
    let after_computed = computed
        .filter(|_| omitted.is_none())
        .and_then(|full| computed_omitted_field(full, async_calls).map(|field| (full, field)));
    if let Some((full, field)) = after_computed {
        shown = full;
        omitted = Some(field);
    }
    if (omitted.is_none() && !async_result_field(&path, async_calls)) || !seen.insert(shown.to_string()) {
        return None;
    }
    Some(match omitted {
        Some(field) => format!(
            "`{shown}` reads `{field}` of the server's `steps.<name>` envelope, a server-only or \
             nondeterministic field the local runtime leaves out, so it is undefined locally. Run it with \
             `--runtime distributed`"
        ),
        None => format!(
            "`{shown}` reads the child `execution_id` of an async `kind: playbook` call, which only the \
             server has (the local child runs in-process), so it is undefined locally. Run it with \
             `--runtime distributed`"
        ),
    })
}

/// The finding message for a subscript `shown` in a guard (see
/// [`reference_finding`]), with the dotted form that reads the same path, if
/// any.
fn guard_subscript_message(shown: &str, dotted: Option<String>) -> String {
    match dotted {
        Some(dotted) => format!(
            "`{shown}`: the local runtime evaluates a `when:` guard with its own condition evaluator, which \
             binds the server's result aliases (`steps.<name>`, `<name>.data`) only by dotted keys (a loop \
             entry as `steps.<name>.0`), so this subscript stays unresolved there. Write `{dotted}`, or run it \
             with `--runtime distributed`"
        ),
        None => format!(
            "`{shown}`: the local runtime evaluates a `when:` guard with its own condition evaluator, which \
             binds the server's result aliases (`steps.<name>`, `<name>.data`) only by dotted keys, so this \
             subscript stays unresolved there, and no dotted form reads it. Run it with `--runtime distributed`"
        ),
    }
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

/// The quoted name of a `steps['<name>']` subscript right after the
/// namespace (`my-step` in `steps['my-step'].status`), if `raw` starts so.
fn namespace_subscript(raw: &str) -> Option<&str> {
    let rest = raw.strip_prefix("steps")?;
    quoted_subscript(rest, 0).map(|(name, _)| name)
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

/// [`omitted_envelope_field`] for a subscripted `steps` reference with a
/// computed subscript ([`subscript_segments`]), read conservatively: a
/// computed step name stands for every workflow step (the first, by name,
/// whose envelope omits the path wins), a computed subscript below it for
/// an index (`steps.each[i].context.command_id`, a loop entry's).
fn computed_omitted_field(shown: &str, async_calls: &AsyncCalls) -> Option<String> {
    let segments = subscript_segments(shown)?;
    let rest = segments.get(2..).filter(|rest| !rest.is_empty())?;
    let (Some(Some("steps")), Some(step)) = (segments.first(), segments.get(1)) else {
        return None;
    };
    let mut names: Vec<&str> = match *step {
        Some(name) => vec![name],
        None => async_calls.workflow_steps.iter().map(String::as_str).collect(),
    };
    names.sort_unstable();
    let rest: Vec<&str> = rest.iter().map(|segment| segment.unwrap_or("0")).collect();
    let rest = rest.join(".");
    names
        .into_iter()
        .find_map(|name| omitted_envelope_field(&format!("steps.{name}.{rest}"), async_calls))
}

/// The components of a subscripted reference (`steps[target].context.id`):
/// each dotted name, literal index (`[0]`) or quoted name (`['a']`) as
/// itself, each computed subscript (`[target]`, `[names[0]]`) as `None`.
/// `None` when the text is no such reference (a quoted name with a `.` in
/// it, an unclosed `[`, an operator).
fn subscript_segments(shown: &str) -> Option<Vec<Option<&str>>> {
    let bytes = shown.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(&c) = bytes.get(i) {
        if c == b'.' || c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'[' {
            let end = closing_bracket(shown, i)?;
            let inner = shown[i + 1..end].trim();
            let quoted = inner
                .chars()
                .next()
                .filter(|q| *q == '\'' || *q == '"')
                .and_then(|q| inner.strip_prefix(q)?.strip_suffix(q));
            out.push(match quoted {
                Some(name) if name.contains('.') => return None,
                Some(name) => Some(name),
                None if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit()) => Some(inner),
                None => None,
            });
            i = end + 1;
        } else if c.is_ascii_alphanumeric() || c == b'_' {
            let start = i;
            while bytes.get(i).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') {
                i += 1;
            }
            out.push(Some(&shown[start..i]));
        } else {
            return None;
        }
    }
    Some(out)
}

/// The byte index of the `]` closing the `[` at byte `open` of `text`
/// (nested brackets and quoted text skipped).
fn closing_bracket(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    for (i, c) in text.bytes().enumerate().skip(open) {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, b'\'' | b'"') => quote = Some(c),
            (None, b'[') => depth += 1,
            (None, b']') => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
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
/// the iteration list.  A read inside the async step itself (a loop
/// pipeline's included) is covered by the conservative in-step check
/// ([`has_async_call`]), not by these.
#[derive(Debug, Default, PartialEq)]
pub(super) struct AsyncCalls {
    /// The steps whose tool is one.
    pub steps: HashSet<String>,
    /// Each tool-pipeline step with the labels of its tasks that are one
    /// (codex r3 #4).
    pub tasks: HashMap<String, HashSet<String>>,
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
            !text.contains("{{")
                && !text.contains("{%")
                && !trimmed.starts_with('{')
                && !matches!(trimmed, "" | "null" | "None")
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
            Some(Value::Sequence(items)) if !looped => {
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
                if !labels.is_empty() && scalar {
                    calls.unflattened.insert(name.to_string());
                }
                if !labels.is_empty() {
                    calls.tasks.insert(name.to_string(), labels);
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
    if super::pipeline_item_is_flat(item) {
        // An absent (or non-string) flat name is the empty label, as the
        // parser reads it (codex r13 #2).
        Some((item.get("name").and_then(Value::as_str).unwrap_or(""), item))
    } else {
        let map = item.as_mapping().filter(|m| m.len() == 1)?;
        let (k, v) = map.iter().next()?;
        Some((k.as_str()?, v))
    }
}

/// The address of a template leaf, a `&str` borrowed from the step as
/// [`strings`] returns it: [`guard_leaves`] tells leaves apart by it, not by
/// their path, so no map key spelling (a tool field named `when`, a key
/// holding `.` or `[`) can pass for a DSL position (codex r13 #1).
pub(super) fn leaf_addr(text: &str) -> usize {
    text.as_ptr() as usize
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
///   map is flattened on the server, codex r7 #3: [`AsyncCalls::unflattened`]).
///
/// A read inside the async step itself is the conservative in-step check's
/// ([`has_async_call`]).
pub(super) fn async_result_field(reference: &str, async_calls: &AsyncCalls) -> bool {
    let parts: Vec<&str> = reference.split('.').collect();
    let reads_id = |rest: &[&str]| matches!(rest, ["execution_id", ..] | ["data", "execution_id", ..]);
    let Some((head, rest)) = parts.split_first() else {
        return false;
    };
    if async_calls.steps.contains(*head) && reads_id(rest) {
        return true;
    }
    let Some(labels) = async_calls.tasks.get(*head) else {
        return false;
    };
    match rest {
        ["data", label, below @ ..] | [label, below @ ..] if labels.contains(*label) => {
            matches!(below, ["execution_id", ..])
        }
        // The flattened form (codex r7 #3).
        _ => !async_calls.unflattened.contains(*head) && reads_id(rest),
    }
}

/// Whether `name` can be a dotted reference component: `[A-Za-z_][A-Za-z0-9_]*`.
pub(crate) fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Every string leaf (map values and sequence items) with its path, plus
/// every map KEY that holds a `{{ }}` / `{% %}` template: both runtimes
/// render structured mapping keys (review r12 #3).  A key's path is the path
/// of its value.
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
                    if s.contains("{{") || s.contains("{%") {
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

/// The expressions in `text`, as the renderer evaluates them
/// ([`noetl_executor::template::scoped_expression_texts`]): every `{{ ... }}`
/// body and every operand of a `{% ... %}` statement (`{% if
/// call.execution_id %}`, a `for` iterable, a `set` value; codex r8 #2),
/// comments and `{% raw %}` blocks skipped.  Each comes with the template
/// locals in scope where it is evaluated (a `for` target, a `set` / `with`
/// name, macro parameters, ...; codex r10 #1): a reference rooted at one of
/// them ([`is_local`]) reads that local, not a workflow result.
pub(super) fn expressions(text: &str) -> Vec<(&str, Vec<&str>)> {
    noetl_executor::template::scoped_expression_texts(text)
}

/// Whether the (folded) `reference` is rooted at one of `locals`, the
/// template locals of its expression ([`expressions`]).
pub(super) fn is_local(reference: &str, locals: &[&str]) -> bool {
    locals.contains(&reference.split('.').next().unwrap_or(reference))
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

    /// Codex r2 #4: a bracket form naming a step that is no dotted
    /// identifier right after the namespace (a step named `a.b`, `my-step`)
    /// is still a finding, recommending a rename: the local runtime binds no
    /// `steps.<name>` for it.  A safe name, a non-identifier key deeper in the
    /// path (`steps['s'].context['x y']`) and a `<step>['data']` alias
    /// resolve as on the server (codex r8 #1) and are quiet.
    #[test]
    fn an_undotted_bracket_component_recommends_a_rename() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: a.b
- step: my-step
- step: s
  tool:
    kind: shell
    command: "{{ steps['a.b'].status }} {{ steps[\"my-step\"].context }} {{ steps['s']['context'] }} {{ a.b['data'] }} {{ steps['s'].context['x y'] }}"
"#,
        )
        .unwrap();
        let names: HashSet<String> = steps.iter().map(|s| s["step"].as_str().unwrap().to_string()).collect();
        let got = alias_findings(&steps, &names);
        let by_ref: Vec<(&str, &str)> = got
            .iter()
            .map(|f| (f.message.split('`').nth(1).unwrap(), f.message.as_str()))
            .collect();
        assert_eq!(by_ref.len(), 2, "{got:#?}");
        assert_eq!(by_ref[0].0, "steps['a.b'].status");
        assert!(by_ref[0].1.contains("`a.b` is no dotted identifier"), "{got:#?}");
        assert!(by_ref[0].1.contains("Rename the step"), "{got:#?}");
        assert_eq!(by_ref[1].0, "steps[\"my-step\"].context");
        assert!(by_ref[1].1.contains("`my-step` is no dotted identifier"), "{got:#?}");
        assert!(by_ref[1].1.contains("Rename the step"), "{got:#?}");
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
    }

    #[test]
    fn namespace_subscripts_are_found() {
        assert_eq!(namespace_subscript("steps['a.b'].status"), Some("a.b"));
        assert_eq!(namespace_subscript("steps[\"my-step\"]"), Some("my-step"));
        assert_eq!(namespace_subscript("steps['ok']['x y']"), Some("ok"));
        assert_eq!(namespace_subscript("steps.a['x y']"), None);
        assert_eq!(namespace_subscript("stepsx['a']"), None);
        assert_eq!(namespace_subscript("steps.a.b"), None);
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

    /// Codex r8 #1: minijinja reads `steps.<name>` and `<step>.data` as
    /// nested objects (noetl/cli#130), so their bracket forms in a template
    /// resolve as on the server and are quiet, with or without a step named
    /// `steps`; a bracket form is checked as the dotted path it reads, so one
    /// reading an omitted envelope field is still that finding.  A `when:`
    /// guard is read by the local condition evaluator, by dotted keys only:
    /// there a bracket-form alias is still a finding, with its dotted rewrite.
    #[test]
    fn bracket_form_result_aliases_resolve_in_templates_not_guards() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: s
  tool:
    kind: shell
    command: "{{ steps['fetch'].status }} {{ fetch[\"data\"].id }} {{ steps.fetch.status }} {{ fetch.data.id }} {{ steps['s'].context['command_id'] }}"
  next:
    - step: s
      when: "{{ steps[\"fetch\"] and fetch['status'] and m['data'] and fetch['data'].id and steps.s.context }}"
"#,
        )
        .unwrap();
        let pair = |p: &str, r: &str| (p.to_string(), r.to_string());
        for names in [&["fetch", "s"][..], &["fetch", "s", "steps"][..]] {
            let names: HashSet<String> = names.iter().map(|s| s.to_string()).collect();
            let got = alias_findings(&steps, &names);
            let at: Vec<(String, String)> = got
                .iter()
                .map(|f| (f.path.clone(), f.message.split('`').nth(1).unwrap().to_string()))
                .collect();
            assert_eq!(
                at,
                vec![
                    pair("workflow[0].tool.command", "steps['s'].context['command_id']"),
                    pair("workflow[0].next[0].when", "steps[\"fetch\"]"),
                    pair("workflow[0].next[0].when", "fetch['data'].id"),
                ],
                "{names:?}: {got:#?}"
            );
            assert!(got[0].message.contains("reads `context.command_id`"), "{got:#?}");
            assert!(got[1].message.contains("`when:` guard"), "{got:#?}");
            assert!(got[1].message.contains("Write `steps.fetch`"), "{got:#?}");
            assert!(got[2].message.contains("Write `fetch.data.id`"), "{got:#?}");
        }
    }

    fn quoted(got: &[Finding]) -> Vec<&str> {
        got.iter().map(|f| f.message.split('`').nth(1).unwrap()).collect()
    }

    fn names_of(steps: &[Value]) -> HashSet<String> {
        steps.iter().map(|s| s["step"].as_str().unwrap().to_string()).collect()
    }

    /// Codex r8 #1: an indexed or unquoted subscript of the `steps`
    /// namespace resolves as on the server (noetl/cli#130), so it is quiet;
    /// with literal subscripts it is checked as the dotted path it reads
    /// (`steps.each[0].context.command_id` is a loop entry's omitted
    /// `command_id`), with a computed one as the reference before it and,
    /// conservatively, the path after it (codex r9 #2).
    #[test]
    fn indexed_and_unquoted_namespace_subscripts_are_checked_like_dotted_ones() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: each
  loop: { in: "{{ [1] }}", iterator: i }
  tool: { kind: noop }
- step: a
  tool: { kind: noop }
- step: s
  tool:
    kind: shell
    command: "{{ steps.each[0].status }} {{ steps[name] }} {{ steps.a['x'] }} {{ steps.a[x].y }} {{ steps['a'][0] }} {{ steps.each [ 1 ] }} {{ steps.each.0.status }} {{ steps.a.status }} {{ xs[0].data }}"
    old: "{{ steps.each[0].context.command_id }} {{ steps['each'][1]['context'].command_id }} {{ steps.a.context.call_index[k] }} {{ steps[name].context.command_id }}"
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        assert_eq!(
            quoted(&got),
            vec![
                "steps.each[0].context.command_id",
                "steps['each'][1]['context'].command_id",
                "steps.a.context.call_index",
                "steps[name].context.command_id",
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.path == "workflow[2].tool.old"), "{got:#?}");
        assert!(got[0].message.contains("reads `context.command_id`"), "{got:#?}");
        assert!(got[2].message.contains("reads `context.call_index`"), "{got:#?}");
        assert!(got[3].message.contains("reads `context.command_id`"), "{got:#?}");
    }

    /// Codex r10 #1: a template local (`{% for steps in rows %}`, a `set`
    /// name) is not the `steps` namespace in its scope; outside it, it is.
    #[test]
    fn template_locals_are_not_namespace_references() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: a
  tool: { kind: noop }
- step: s
  tool:
    kind: shell
    command: "{% for steps in rows %}{{ steps.a.context.command_id }}{% endfor %}{% set steps = {} %}{{ steps.a.context.call_index }}"
    old: "{% for steps in rows %}{% endfor %}{{ steps.a.context.command_id }}"
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        assert_eq!(quoted(&got), vec!["steps.a.context.command_id"], "{got:#?}");
        assert_eq!(got[0].path, "workflow[1].tool.old", "{got:#?}");
    }

    /// Codex r9 #2: the path after a computed `steps` subscript is checked
    /// for omitted envelope fields, conservatively: a computed step name is
    /// any workflow step, a computed subscript below it an index.  A path
    /// that reads no omitted field under any of them stays quiet.
    #[test]
    fn the_path_after_a_computed_namespace_subscript_is_checked() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: each
  loop: { in: "{{ [1] }}", iterator: i }
  tool: { kind: noop }
- step: a
  tool: { kind: noop }
- step: s
  tool:
    kind: shell
    command: "{{ steps[target].context.command_id }} {{ steps[t][0].context.command_id }} {{ steps.each[i].context.command_id }} {{ steps[names[0]]['context'].call_index }} {{ steps[target].context.command_id | default('') }}"
    quiet: "{{ steps[target].status }} {{ steps[target].context.result.status }} {{ steps.a[i].context.command_id }} {{ steps[target] }} {{ steps[t]['a.b'].context }}"
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        assert_eq!(
            quoted(&got),
            vec![
                "steps[target].context.command_id",
                "steps[t][0].context.command_id",
                "steps.each[i].context.command_id",
                "steps[names[0]]['context'].call_index",
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.path == "workflow[2].tool.command"), "{got:#?}");
        assert!(got[0].message.contains("reads `context.command_id`"), "{got:#?}");
        assert!(got[3].message.contains("reads `context.call_index`"), "{got:#?}");
    }

    #[test]
    fn subscript_segments_and_computed_fields() {
        assert_eq!(
            subscript_segments("steps[target].context.command_id"),
            Some(vec![Some("steps"), None, Some("context"), Some("command_id")])
        );
        assert_eq!(
            subscript_segments("steps[a[0]]['x'] [1]"),
            Some(vec![Some("steps"), None, Some("x"), Some("1")])
        );
        assert_eq!(subscript_segments("steps['a.b'].x"), None);
        assert_eq!(subscript_segments("steps[a"), None);
        let async_calls = AsyncCalls {
            workflow_steps: ["a".to_string()].into(),
            ..AsyncCalls::default()
        };
        let field = |shown: &str| computed_omitted_field(shown, &async_calls);
        assert_eq!(
            field("steps[x].context.command_id").as_deref(),
            Some("context.command_id")
        );
        assert_eq!(field("steps.a[x]").as_deref(), None);
        assert_eq!(field("steps.b[x].context.command_id"), None, "no such step");
        assert_eq!(field("steps[x]"), None);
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
        // The bracket form still reports: templates resolve brackets now, so
        // it is the same async child `execution_id` divergence.
        assert!(got[2].message.contains("child `execution_id` of an async"), "{got:#?}");
    }
    /// Codex r6 #1, round 17: in a step with an async `kind: playbook` call
    /// (a loop step's included), every `output.<...>.execution_id` in a
    /// `set:` warns, conservatively (each text once per step: the non-async
    /// `echo` task's `output.execution_id` repeats `go`'s).  Other `output`
    /// fields and a `return_result: true` call's `set:` are quiet.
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
                ("workflow[2].set.ctx.pipe", "output.echo.execution_id"),
                ("workflow[3].set.ctx.each", "output.execution_id"),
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

    /// Codex r6 #2: a loop pipeline with an async task is an async step, so
    /// its `execution_id` reads are findings; the loop step's envelope and result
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

    /// Round 17 (owner decision): in a step with an async `kind: playbook`
    /// call, every reference with a path component named `execution_id` is
    /// a finding, in every field (`when:`, `args:`, `loop:`, the tasks and
    /// their `input:` / `set:`, the step's `set:`, `next:`, `case:`,
    /// `output:`), whatever its head and whether or not the async task ran
    /// yet: dotted, indexed (`y.0.execution_id`), quoted (`x['execution_id']`)
    /// and after a subscript (`rows[0].execution_id`, shown whole).  A bare
    /// `execution_id`, `execution_id_x` and a string literal are not.
    #[test]
    fn every_execution_id_read_in_an_async_step_is_reported() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: pipe
  when: "{{ a.execution_id }}"
  args: { a: "{{ b.data.execution_id }}" }
  tool:
    - name: first
      kind: shell
      command: "{{ c.execution_id }} {{ execution_id }} {{ c.execution_id_x }} {{ 'x.execution_id' }}"
    - name: go
      kind: playbook
      path: child.yaml
      input: { x: "{{ d.execution_id }}" }
      set: { ctx.own: "{{ y.0.execution_id }}" }
    - name: after
      kind: shell
      command: "{{ x['execution_id'] }} {{ rows[0].execution_id }}"
  set: { ctx.done: "{{ go.data.execution_id }}" }
  next:
    - step: lp
      when: "{{ f.execution_id }}"
  case:
    - when: "{{ g.execution_id }}"
      then: [{ step: lp }]
  output: { id: "{{ h.execution_id }}" }
- step: lp
  loop: { in: "{{ i.execution_id }}", iterator: i }
  tool: { kind: playbook, path: child.yaml }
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
                ("workflow[0].when", "a.execution_id"),
                ("workflow[0].args.a", "b.data.execution_id"),
                ("workflow[0].tool[0].command", "c.execution_id"),
                ("workflow[0].tool[1].input.x", "d.execution_id"),
                ("workflow[0].tool[1].set.ctx.own", "y.0.execution_id"),
                ("workflow[0].tool[2].command", "x['execution_id']"),
                ("workflow[0].tool[2].command", "rows[0].execution_id"),
                ("workflow[0].set.ctx.done", "go.data.execution_id"),
                ("workflow[0].next[0].when", "f.execution_id"),
                ("workflow[0].case[0].when", "g.execution_id"),
                ("workflow[0].output.id", "h.execution_id"),
                ("workflow[1].loop.in", "i.execution_id"),
            ],
            "{got:#?}"
        );
        assert!(got.iter().all(|f| f.rule == RULE_LOCAL_RUNTIME), "{got:#?}");
        assert!(
            got.iter()
                .all(|f| f.message.contains("does not track where the async result is copied")),
            "{got:#?}"
        );
    }

    #[test]
    fn execution_id_components_are_found() {
        assert!(reads_execution_id_segment("a.execution_id"));
        assert!(reads_execution_id_segment("a.b.execution_id.c"));
        assert!(!reads_execution_id_segment("execution_id"));
        assert!(!reads_execution_id_segment("a.child_execution_id"));
        assert!(expression_reads_execution_id(" rows[0].execution_id "));
        assert!(expression_reads_execution_id("x[0]['execution_id']"));
        assert!(expression_reads_execution_id("f(x) . execution_id"));
        assert!(!expression_reads_execution_id("execution_id"));
        assert!(!expression_reads_execution_id("'a.execution_id'"));
        assert!(!expression_reads_execution_id("x['execution_id_2']"));
        assert!(!expression_reads_execution_id("x | execution_id"));
    }

    /// Whether the leaf at `path` of `step` (based at `base`) is a guard.
    fn guard_at(step: &Value, base: &str, path: &str) -> bool {
        let mut leaves = Vec::new();
        strings(step, base, &mut leaves);
        let (_, text) = leaves
            .iter()
            .find(|(at, _)| at == path)
            .unwrap_or_else(|| panic!("no leaf at {path}: {leaves:?}"));
        guard_leaves(step).contains(&leaf_addr(text))
    }

    /// Codex r7 #3: the server flattens a pipeline's `{label: result}` map
    /// only when every result is an object, so another step's flat
    /// `<pipe>.execution_id` / `<pipe>.data.execution_id` is a finding only
    /// when no task's result is never an object (a `kind: noop` with a
    /// literal scalar `result:`, named or not); the labelled forms stay
    /// findings.  Inside the async step itself (its `set:`), every
    /// `execution_id` read is one (round 17).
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
                ("workflow[0].set.ctx.id", "output.execution_id"),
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
    /// under it, so for other steps whether it is an async call (and whether
    /// it is never an object) follows task order.  Inside the async step,
    /// every `execution_id` read warns (round 17; each text once per step).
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

    /// Codex r13 #1, revisited by codex r8 #1: templates index the
    /// envelope's data as on the server (noetl/cli#130), so an indexed or
    /// dotted index inside it is quiet in a plain template, and so is a loop
    /// entry's index.  A guard resolves the dotted index only: a subscript
    /// there recommends it.
    #[test]
    fn an_index_inside_envelope_data_resolves_in_templates() {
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
            vec![(
                "workflow[2].next[0].when",
                "steps.fetch.context.result.context.data.items[2].id"
            )],
            "{got:#?}"
        );
        assert!(
            got[0]
                .message
                .contains("Write `steps.fetch.context.result.context.data.items.2.id`"),
            "{got:#?}"
        );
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
    /// template ([`guard_leaves`], which the result-shape check uses).  An
    /// indexed read of the envelope data is quiet in both since codex r8 #1.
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
        // Templates index arrays as guards do now (codex r8 #1): no
        // position is a finding.
        let got = alias_findings(&steps, &names_of(&steps));
        assert!(got.is_empty(), "{got:#?}");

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

    /// Round 17: a label read after the pipeline ends, in the same async
    /// step (its `set:`, `next:` guard and arc `set:`, `case:`), is a
    /// finding: the conservative rule accepts this false positive (the
    /// label is unbound there on both runtimes).  The same read in a step
    /// without an async call is quiet.
    #[test]
    fn a_label_reused_after_the_pipeline_in_an_async_step_warns() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: pipe
  tool:
    - name: child
      kind: playbook
      path: child.yaml
  set: { ctx.a: "{{ child.execution_id }}", ctx.b: "{{ pipe.child.execution_id }}" }
  next:
    spec: { mode: exclusive }
    arcs:
      - step: other
        when: "{{ child.data.execution_id }}"
        set: { ctx.c: "{{ child.data.execution_id }} {{ c.execution_id }}" }
  case:
    - when: "{{ d.execution_id }}"
      then: [{ step: other }]
- step: other
  tool: { kind: shell, command: "{{ child.execution_id }} {{ row.execution_id }}" }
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
                ("workflow[0].set.ctx.a", "child.execution_id"),
                ("workflow[0].set.ctx.b", "pipe.child.execution_id"),
                ("workflow[0].next.arcs[0].when", "child.data.execution_id"),
                ("workflow[0].next.arcs[0].set.ctx.c", "c.execution_id"),
                ("workflow[0].case[0].when", "d.execution_id"),
            ],
            "{got:#?}"
        );
    }

    /// Round 17: an async result copied through a dotted `set:` key
    /// (`box.child`) and read in a later task warns, with no value-flow
    /// tracking: every `execution_id` read in the async step does.
    #[test]
    fn a_dotted_set_copy_of_an_async_result_warns() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: pipe
  tool:
    - name: child
      kind: playbook
      path: child.yaml
      set: { box.child: "{{ output }}" }
    - name: later
      kind: shell
      input: { wrapped: { inner: "{{ box.child }}" } }
      command: "{{ box.child.execution_id }} {{ wrapped.inner.data.execution_id }}"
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
                ("workflow[0].tool[1].command", "box.child.execution_id"),
                ("workflow[0].tool[1].command", "wrapped.inner.data.execution_id"),
            ],
            "{got:#?}"
        );
    }

    /// Round 17: outside an async step, only the direct reads of an async
    /// step's result stay findings (`<call>.execution_id`, through the
    /// `steps.<call>` envelope), with the precise message; any other
    /// `execution_id` read (a row's, the bare current execution id) is quiet.
    #[test]
    fn outside_an_async_step_only_direct_reads_warn() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: call
  tool: { kind: playbook, path: child.yaml }
- step: plain
  tool:
    kind: shell
    command: "{{ row.execution_id }} {{ execution_id }} {{ rows[0].execution_id }} {{ call.execution_id }} {{ steps.call.context.result.context.data.execution_id }}"
"#,
        )
        .unwrap();
        let got = alias_findings(&steps, &names_of(&steps));
        assert_eq!(
            quoted(&got),
            vec![
                "call.execution_id",
                "steps.call.context.result.context.data.execution_id"
            ],
            "{got:#?}"
        );
        assert!(got[0].message.contains("child `execution_id` of an async"), "{got:#?}");
        assert!(!got[0].message.contains("does not track"), "{got:#?}");
        assert!(
            got[1]
                .message
                .contains("reads `context.result.context.data.execution_id`"),
            "{got:#?}"
        );
    }

    /// Codex r8 #2: the renderer executes `{% ... %}` statements, so their
    /// operands are scanned like `{{ }}` bodies: `{% if call.execution_id %}`
    /// after an async `kind: playbook` call takes another branch locally and
    /// is a finding, as are a `set` value and a `for` iterable.  Comments and
    /// `{% raw %}` blocks are skipped.
    #[test]
    fn statement_operands_are_scanned() {
        let steps: Vec<Value> = serde_yaml::from_str(
            r#"
- step: call
  tool: { kind: playbook, path: child.yaml }
- step: s
  tool:
    kind: shell
    command: "{% if call.execution_id %}a{% endif %}{% set id = steps.call.context.result.context.data.execution_id -%}{# {{ call['execution_id'] }} #}{% raw %}{{ call.data.execution_id }}{% endraw %}{% for r in steps.call.context.command_id %}{% endfor %}"
  next:
    - step: call
      when: "{{ call.status == 'started' }}"
      set: { ok: "{% if call.data.execution_id %}y{% endif %}" }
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
                ("workflow[1].tool.command", "call.execution_id"),
                (
                    "workflow[1].tool.command",
                    "steps.call.context.result.context.data.execution_id"
                ),
                ("workflow[1].tool.command", "steps.call.context.command_id"),
                ("workflow[1].next[0].set.ok", "call.data.execution_id"),
            ],
            "{got:#?}"
        );
        assert!(got[0].message.contains("child `execution_id`"), "{got:#?}");
        assert!(got[2].message.contains("reads `context.command_id`"), "{got:#?}");
    }
}
