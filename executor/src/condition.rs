//! Condition evaluation — simple template-style equality / contains
//! / truthy checks (`evaluate_condition`) and full Rhai expression
//! evaluation (`evaluate_rhai_condition`).
//!
//! Extracted from `repos/cli/src/playbook_runner.rs` lines 771-911
//! in R-1.1 PR-2b per § H.10.3 of Appendix H of the global hybrid
//! cloud blueprint.  Both the CLI's tree walker and the worker's
//! NATS-mode runner evaluate `when` / `case` conditions the same
//! way; this module is the shared implementation.

use anyhow::Result;
use rhai::{Dynamic, Engine, Map, Scope};
use std::collections::HashMap;
use std::sync::LazyLock;

/// The engine for [`evaluate_rhai_condition`], built once per process with
/// its comparison helpers (`eq`, `ne`, `contains`).  Every evaluation gets a
/// fresh [`Scope`], and nothing registers anything on the engine after it is
/// built, so script variables and functions never carry over.  Two parts of
/// an engine do live for the process: its string interner (a bounded cache
/// of parsed identifiers and literals, shared behind a lock) and its module
/// resolver, which is the default file resolver with its cache turned off,
/// so an `import` reads the file each time, as with an engine per call.
/// Building an `Engine` (its standard packages) on every condition was a
/// measurable share of a condition's cost.
static RHAI_CONDITION_ENGINE: LazyLock<Engine> = LazyLock::new(|| {
    let mut engine = Engine::new();
    let mut files = rhai::module_resolvers::FileModuleResolver::new();
    files.enable_cache(false);
    engine.set_module_resolver(files);
    engine.register_fn("eq", |a: &str, b: &str| -> bool { a == b });
    engine.register_fn("ne", |a: &str, b: &str| -> bool { a != b });
    engine.register_fn("contains", |haystack: &str, needle: &str| -> bool {
        haystack.contains(needle)
    });
    engine
});

/// Evaluate a simple template-style condition.  Supports:
///
/// - `{{ var == "value" }}`
/// - `{{ var != "value" }}`
/// - `{{ 'value' in var }}`
/// - `{{ var not in [a, b] }}`
/// - `{{ not expr }}` (unary; comparisons bind tighter, then `not`, then `and`, then `or`)
/// - `{{ var }}` (truthy check)
/// - compounds of those joined by `and` / `or`
///
/// `and` binds tighter than `or`, `not` binds tighter than `and`, and
/// parentheses group, matching the Jinja expression the server renders for
/// the same `when:`. `and` / `or` are split only outside quoted strings and
/// brackets, so `name == "a and b"` and `x in ["a and b"]` stay one clause.
/// Variable references are substituted from the supplied `variables` map
/// before the comparison is run.
pub fn evaluate_condition(condition: &str, variables: &HashMap<String, String>) -> Result<bool> {
    let _profile = crate::profile::span(crate::profile::Phase::Conditions);
    evaluate_expression(condition, variables)
}

/// Evaluate a step `when:` or transition guard as written in the playbook,
/// rendering it exactly once, as the server does (orchestrate-core
/// `TemplateRenderer::evaluate_condition`: render, then truthiness).
///
/// - No `{{ }}`: the text is an expression; identifiers are substituted once
///   ([`evaluate_condition`]).
/// - One whole `{{ token }}` the template renderer resolves (`{{ a }}`,
///   `{{ x | lower }}`, `{{ step.result }}`): the value is the result, checked
///   for truthiness only.  It is never read as an expression, so a value that
///   names another variable (`a: b`) is the string `b`, truthy (review r9 #1).
/// - One whole `{{ name }}` / `{{ a.b }}` that nothing binds: undefined, which
///   the server (minijinja chainable undefined) renders as `""`, so FALSE
///   (review r11 #1).  Raw text without `{{ }}` is not affected.
/// - One whole `{{ expression }}` the renderer leaves alone
///   (`{{ a == 'x' }}`): evaluated with identifiers substituted once.
/// - Template tokens mixed with text (`{{ a }} == 'x'`,
///   [`is_mixed_template_guard`]): as on the server, the whole string is
///   rendered and the TEXT is checked for truthiness; the text outside the
///   tokens is never evaluated as an expression (review r10 #2).  So with
///   `a: b`, `{{ a }} == 'false'` renders `b == 'false'`, which is true.  A
///   token the renderer resolves is its value, an unbound name renders `""`,
///   any other token is evaluated as an expression and renders `true` /
///   `false`.  The CLI reports such a
///   guard as a `local_runtime` finding (`--strict` refuses it).
pub fn evaluate_guard(
    guard: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
) -> Result<bool> {
    let _profile = crate::profile::span(crate::profile::Phase::Conditions);
    let trimmed = guard.trim();
    if !trimmed.contains("{{") {
        return evaluate_condition(trimmed, variables);
    }
    if !is_mixed_template_guard(trimmed) {
        let (value, count) =
            crate::template::render_template_tokens_with(trimmed, variables, step_results, &|v| Some(v.to_string()))
                .expect("identity wrap never refuses");
        return if count == 1 {
            Ok(is_truthy_text(&value))
        } else if is_undefined_path(trimmed, variables, step_results) {
            Ok(false)
        } else {
            evaluate_condition(trimmed, variables)
        };
    }
    Ok(is_truthy_text(&render_mixed_guard(trimmed, variables, step_results)?))
}

/// A `{{ name }}` / `{{ a.b.c }}` token naming a plain identifier path that
/// nothing in the local context binds.  The server renders it with
/// minijinja's chainable undefined, i.e. `""` (falsy), so it is never read as
/// an expression: as bare text, `missing` would be truthy (review r11 #1).
/// The literals `true` / `false` / `none` (either case) are not names.
fn is_undefined_path(token: &str, variables: &HashMap<String, String>, step_results: &HashMap<String, String>) -> bool {
    let Some(inner) = token
        .trim()
        .strip_prefix("{{")
        .and_then(|t| t.strip_suffix("}}"))
        .map(str::trim)
    else {
        return false;
    };
    let is_path = !inner.is_empty()
        && inner.split('.').enumerate().all(|(i, seg)| {
            let mut chars = seg.chars();
            match chars.next() {
                Some(c) if c.is_ascii_alphabetic() || c == '_' || (i > 0 && c.is_ascii_digit()) => {
                    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
                }
                _ => false,
            }
        });
    if !is_path || matches!(inner, "true" | "True" | "false" | "False" | "none" | "None") {
        return false;
    }
    // `steps.result` / `steps.<x>.result` is the server's result namespace,
    // never a step so named (as in `resolve_plain`, noetl/cli#131).
    let bound_result = inner
        .strip_suffix(".result")
        .filter(|step| *step != "steps" && !step.starts_with("steps."))
        .is_some_and(|step| step_results.contains_key(step));
    !variables.contains_key(inner) && !bound_result
}

/// A guard with template tokens AND other text (`{{ a }} == 'x'`,
/// `{{ a }}{{ b }}`): not one whole `{{ ... }}`.  The server renders it and
/// checks the rendered text for truthiness, so any comparison outside the
/// braces is text, almost always true.
pub fn is_mixed_template_guard(guard: &str) -> bool {
    let t = guard.trim();
    t.contains("{{") && !(t.starts_with("{{") && t.ends_with("}}") && t.matches("{{").count() == 1)
}

/// Render every `{{ ... }}` token of a mixed guard once: a token the template
/// renderer resolves is its value, any other is evaluated as an expression
/// (`true` / `false`).  Text outside the tokens is kept as written.
fn render_mixed_guard(
    guard: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
) -> Result<String> {
    let mut out = String::with_capacity(guard.len());
    let mut rest = guard;
    while let Some(start) = rest.find("{{") {
        let Some(len) = rest[start..].find("}}").map(|e| e + 2) else {
            break;
        };
        out.push_str(&rest[..start]);
        let token = &rest[start..start + len];
        let (value, count) =
            crate::template::render_template_tokens_with(token, variables, step_results, &|v| Some(v.to_string()))
                .expect("identity wrap never refuses");
        if count == 1 {
            out.push_str(&value);
        } else if !is_undefined_path(token, variables, step_results) {
            // (An undefined name renders as "" on the server: review r11 #1.)
            out.push_str(if evaluate_condition(token, variables)? {
                "true"
            } else {
                "false"
            });
        }
        rest = &rest[start + len..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The server's truthiness of a rendered value (see [`eval_clause`]).
fn is_truthy_text(value: &str) -> bool {
    !matches!(
        value.trim().to_lowercase().as_str(),
        "" | "false" | "0" | "no" | "none" | "null" | "off" | "{}" | "[]"
    )
}

/// [`evaluate_condition`].
fn evaluate_expression(condition: &str, variables: &HashMap<String, String>) -> Result<bool> {
    // Extract content from {{ ... }} if present.
    let templated = condition.trim().starts_with("{{") && condition.trim().ends_with("}}");
    let expression = if templated {
        condition
            .trim()
            .strip_prefix("{{")
            .unwrap()
            .strip_suffix("}}")
            .unwrap()
            .trim()
    } else {
        condition.trim()
    };

    // Replace variables within the expression.
    //
    // noetl/cli#76 — this loop used to iterate `variables` directly.  That is a
    // `HashMap`, so the iteration order is randomised per instance, and each
    // step is a naive substring `replace`.  When one variable NAME is a prefix
    // of another the result depends on which happened to come first:
    //
    //   vars: status="ok", status_code="200"   expression: status_code == "200"
    //     status_code first ->  200 == "200"      -> TRUE
    //     status      first ->  ok_code == "200"  -> FALSE
    //
    // Measured over 2000 constructions of that exact map: 858 true / 1142
    // false.  That is the whole of cli#76's "a true `when:` arc takes its
    // branch only about half the time" — the arc order is deterministic (a
    // `Vec`, first match wins); the CONDITION was not.
    //
    // Fixed by making the order total and prefix-safe: longest key first, ties
    // broken lexicographically.  A longer name is therefore always substituted
    // before any name that is a prefix of it, and the same inputs now always
    // produce the same expression.
    //
    // noetl/cli#127 (Codex r3): the substring `replace` itself is gone.  With
    // workload keys bound bare, as on the server (`a`, `b`, `out`, ...), a
    // substring pass rewrote the `a` inside `and` and the text inside quoted
    // literals.  Only a whole identifier token outside quotes is substituted
    // now; an exact key match makes the longest-first order moot.
    if let Some(op) = relational_operator(expression, templated) {
        anyhow::bail!(
            "condition `{expression}`: the relational operator `{op}` is not supported by the local runtime's \
             condition evaluator (it would be read as a truthy check). Use `==`, `!=` or `in`, or run the \
             playbook with --runtime distributed"
        );
    }
    let rendered = substitute_variables(expression, variables).map_err(|name| {
        anyhow::anyhow!(
            "condition `{expression}`: the value of `{name}` contains both a single and a double quote, so \
             the local runtime's condition evaluator cannot embed it as data safely. Remove one quote kind \
             from the value, or run the playbook with --runtime distributed"
        )
    })?;

    // noetl/cli#112 — a compound `and` / `or` used to fall out of the single
    // comparison arms below (splitting `a == "x" and b == "y"` on `==` yields
    // three pieces, not two) and land in the truthy check. The leftover text
    // is never the literal "false", so the whole expression was true and the
    // arc fired. `and` / `or` are words here, same spelling the server's
    // Jinja `when:` uses; `and` binds tighter, parentheses group.
    Ok(eval_bool_expr(&rendered))
}

/// `or` (looser) then `and`, then unary `not`, with parentheses, over the clause checks.
fn eval_bool_expr(expr: &str) -> bool {
    let expr = expr.trim();
    if let Some(inner) = unwrap_parens(expr) {
        return eval_bool_expr(inner);
    }
    let or_parts = split_top_level(expr, "or");
    if or_parts.len() > 1 {
        return or_parts.iter().any(|part| eval_bool_expr(part));
    }
    let and_parts = split_top_level(expr, "and");
    if and_parts.len() > 1 {
        return and_parts.iter().all(|part| eval_bool_expr(part));
    }
    if let Some(rest) = strip_unary_not(expr) {
        return !eval_bool_expr(rest);
    }
    eval_clause(expr)
}

/// Leading `not` as a word (`not x`, not `note` or `nothing`).
fn strip_unary_not(expr: &str) -> Option<&str> {
    let expr = expr.trim();
    if !word_at(expr, 0, "not") {
        return None;
    }
    Some(expr["not".len()..].trim_start())
}

/// One comparison or a truthy check. No `and` / `or` remains at this level.
fn eval_clause(rendered: &str) -> bool {
    if let Some((left, right)) = split_top_level_binop(rendered, "==") {
        return strip_quotes(left) == strip_quotes(right);
    }

    if let Some((left, right)) = split_top_level_binop(rendered, "!=") {
        return strip_quotes(left) != strip_quotes(right);
    }

    // `not in` before `in`, or `x not in y` is read as the `in` of `x not`.
    if let Some((left, right)) = split_top_level_binop(rendered, "not in") {
        return !is_in(left, right);
    }

    // 'in' operator (e.g., "'value' in var", "var in list", or "var in [a, b]").
    if let Some((left, right)) = split_top_level_binop(rendered, "in") {
        return is_in(left, right);
    }

    // Truthy check.
    //
    // noetl/ai-meta#231 — this used to be a CASE-SENSITIVE `value != "false"`.
    // The template engine renders a boolean Python-style, so a `when:` guard on
    // a false boolean rendered `"False"`, which is neither empty nor the
    // lowercase literal, and the arc fired anyway.  Deterministically wrong in
    // one direction, which is the other half of noetl/cli#76: the substitution
    // ordering above made a true arc fire about half the time, and this made a
    // FALSE arc fire every time.
    //
    // The falsy set is also aligned with the server's
    // `orchestrate-core::TemplateRenderer::evaluate_condition`, which already
    // lower-cases and already treats these as falsy.  This module's own doc
    // comment claims the CLI tree walker and the worker runner "evaluate
    // `when` / `case` conditions the same way" — they did not evaluate them the
    // same way as the server, so one playbook could take different branches in
    // `--runtime local` and on a cluster.  That divergence is a defect in its
    // own right.
    is_truthy_text(&strip_quotes(rendered))
}

/// Words of the expression language, never variable references.
const KEYWORDS: &[&str] = &["and", "or", "not", "in", "is"];

/// Replace every variable reference with its quoted value.  A reference is a
/// whole identifier token (`[A-Za-z_][A-Za-z0-9_.]*`, not preceded by an
/// identifier character) outside quoted literals whose text is exactly a key
/// of `variables`.  Anything else is left as written.
///
/// Errors with the variable name when a value cannot be quoted as data (see
/// [`quote_substituted`]).
fn substitute_variables(expr: &str, variables: &HashMap<String, String>) -> std::result::Result<String, String> {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
    let mut out = String::with_capacity(expr.len());
    let mut quote: Option<char> = None;
    let mut prev: Option<char> = None;
    let mut chars = expr.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
        } else if c == '\'' || c == '"' {
            quote = Some(c);
        } else if (c.is_ascii_alphabetic() || c == '_') && !prev.is_some_and(ident) {
            let mut end = i + c.len_utf8();
            while let Some(&(j, d)) = chars.peek() {
                if !ident(d) {
                    break;
                }
                end = j + d.len_utf8();
                chars.next();
            }
            let token = &expr[i..end];
            match variables.get(token) {
                // The value is data, not syntax. Quote it so an `and` / `or`
                // or a quote inside the value (for example `land and sea`,
                // `'x' or true`) is never read as an operator (review r5 #4).
                Some(v) if !KEYWORDS.contains(&token) => {
                    out.push_str(&quote_substituted(v).ok_or_else(|| token.to_string())?)
                }
                _ => out.push_str(token),
            }
            prev = token.chars().next_back();
            continue;
        }
        out.push(c);
        prev = Some(c);
    }
    Ok(out)
}

/// A relational operator (`<`, `>`, `<=`, `>=`) outside quoted literals.  The
/// evaluator has no ordering comparisons; without this check `x > 5` fell
/// through to the truthy test and was always true.
///
/// In a `{{ ... }}` expression (`templated`) every unquoted `<` / `>` is an
/// operator, `{{ n>5 }}` included (review r5 #3).
///
/// Raw text that is not a template may be a rendered value that is markup
/// (`<html>`, `<b>x</b>`), so there an operator is recognised in two shapes
/// only (review r8 #1):
///
/// - spaced: an unquoted `<`, `>`, `<=` or `>=` with whitespace on both sides,
///   anywhere in the text (`n > 5`, `a == 'x' and n >= 1`);
/// - compact: a whole clause (after splitting on top-level `and` / `or`, and
///   removing a leading `not` and wrapping parentheses) that is exactly
///   `<operand><op><operand>`, where an operand is an identifier
///   (`[A-Za-z_][A-Za-z0-9_.]*`), a number (`-?digits[.digits]`) or a quoted
///   literal: `n>5`, `n>=5`, `a<b`, `x.y<='z'`.
///
/// Markup never has that compact shape: a tag starts with `<` (no left
/// operand) and closes with `>` (`<html>`), and `x<br>` or `a<b>c` leave text
/// after the right operand.  A rendered value that is literally `a<b` is
/// refused; that is loud, never a silently-true branch.
fn relational_operator(expr: &str, templated: bool) -> Option<&'static str> {
    if !templated {
        if let Some(op) = compact_relational_clause(expr) {
            return Some(op);
        }
    }
    let mut quote: Option<char> = None;
    for (i, c) in expr.char_indices() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            continue;
        }
        if c != '<' && c != '>' {
            continue;
        }
        let op: &'static str = match (c, expr[i + 1..].starts_with('=')) {
            ('<', true) => "<=",
            ('>', true) => ">=",
            ('<', false) => "<",
            _ => ">",
        };
        let before = expr[..i].chars().next_back();
        let after = expr[i + op.len()..].chars().next();
        if templated || (before.is_some_and(char::is_whitespace) && after.is_some_and(char::is_whitespace)) {
            return Some(op);
        }
    }
    None
}

/// The operator of the first clause of raw text that is exactly
/// `<operand><op><operand>` (see [`relational_operator`]).
fn compact_relational_clause(expr: &str) -> Option<&'static str> {
    let expr = expr.trim();
    if let Some(inner) = unwrap_parens(expr) {
        return compact_relational_clause(inner);
    }
    for sep in ["or", "and"] {
        let parts = split_top_level(expr, sep);
        if parts.len() > 1 {
            return parts.iter().find_map(|part| compact_relational_clause(part));
        }
    }
    if let Some(rest) = strip_unary_not(expr) {
        return compact_relational_clause(rest);
    }
    let rest = expr[operand_len(expr)?..].trim_start();
    let op = ["<=", ">=", "<", ">"].into_iter().find(|op| rest.starts_with(op))?;
    let rest = rest[op.len()..].trim_start();
    rest[operand_len(rest)?..].trim().is_empty().then_some(op)
}

/// Byte length of the identifier, number or quoted literal that starts `s`.
fn operand_len(s: &str) -> Option<usize> {
    let first = s.chars().next()?;
    if first == '\'' || first == '"' {
        return s[1..].find(first).map(|end| end + 2);
    }
    if first.is_ascii_alphabetic() || first == '_' {
        return Some(
            s.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
                .unwrap_or(s.len()),
        );
    }
    let digits = |t: &str| t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let sign = usize::from(first == '-');
    let int = digits(&s[sign..]);
    if int == 0 {
        return None;
    }
    let mut len = sign + int;
    if s[len..].starts_with('.') {
        let frac = digits(&s[len + 1..]);
        if frac > 0 {
            len += 1 + frac;
        }
    }
    Some(len)
}

/// A substituted value as one quoted literal, delimited by the quote kind the
/// value does not contain (the evaluator has no escapes).  `None` when it
/// contains both kinds: refusing is the only safe choice until the evaluator
/// parses escapes.
fn quote_substituted(value: &str) -> Option<String> {
    if !value.contains('"') {
        Some(format!("\"{value}\""))
    } else if !value.contains('\'') {
        Some(format!("'{value}'"))
    } else {
        None
    }
}

fn strip_quotes(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\''))) {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

/// Membership: a bracketed list is an exact element check; otherwise a substring.
fn is_in(left: &str, right: &str) -> bool {
    let needle = strip_quotes(left);
    if let Some(items) = parse_bracket_list(right) {
        return items.iter().any(|item| strip_quotes(item) == needle);
    }
    // Substituted lists are quoted (`"[a, b]"`), so try again after unquoting.
    if let Some(items) = parse_bracket_list(&strip_quotes(right)) {
        return items.iter().any(|item| strip_quotes(item) == needle);
    }
    strip_quotes(right).contains(&needle)
}

fn parse_bracket_list(s: &str) -> Option<Vec<String>> {
    let s = s.trim();
    if !is_wrapped_in(s, '[', ']') {
        return None;
    }
    let inner = s[1..s.len() - 1].trim();
    if inner.is_empty() {
        return Some(Vec::new());
    }
    Some(
        split_top_level_kind(inner, ",", OpKind::Exact)
            .into_iter()
            .map(|item| item.trim().to_string())
            .filter(|item| !item.is_empty())
            .collect(),
    )
}

fn is_wrapped_in(expr: &str, open: char, close: char) -> bool {
    let expr = expr.trim();
    if expr.len() < 2 || !expr.starts_with(open) || !expr.ends_with(close) {
        return false;
    }
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for (i, c) in expr.char_indices() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
        } else if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return i + c.len_utf8() == expr.len();
            }
        }
    }
    false
}

#[derive(Clone, Copy)]
enum OpKind {
    /// `and` / `or` / `in` / `not in` — word boundaries, so `land` is not `and`.
    Word,
    /// `==`, `!=`, or a list comma — exact match, no word boundaries.
    Exact,
}

/// Split on a top-level `and` / `or` word. Quoted text and groups in `()`, `[]`,
/// or `{}` stay intact, so `name == "a and b"` is still one clause.
fn split_top_level<'a>(expr: &'a str, op: &str) -> Vec<&'a str> {
    split_top_level_kind(expr, op, OpKind::Word)
}

/// Split on a comparison operator. Exactly one top-level occurrence becomes a pair.
fn split_top_level_binop<'a>(expr: &'a str, op: &str) -> Option<(&'a str, &'a str)> {
    let kind = if op.chars().any(|c| c.is_ascii_alphabetic()) {
        OpKind::Word
    } else {
        OpKind::Exact
    };
    let parts = split_top_level_kind(expr, op, kind);
    if parts.len() == 2 {
        Some((parts[0], parts[1]))
    } else {
        None
    }
}

fn split_top_level_kind<'a>(expr: &'a str, op: &str, kind: OpKind) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut chars = expr.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 && op_at(expr, i, op, kind) => {
                parts.push(expr[start..i].trim());
                let next = i + op.len();
                while chars.peek().is_some_and(|&(j, _)| j < next) {
                    chars.next();
                }
                start = next;
            }
            _ => {}
        }
    }
    parts.push(expr[start..].trim());
    parts
}

fn op_at(expr: &str, i: usize, op: &str, kind: OpKind) -> bool {
    match kind {
        OpKind::Word => word_at(expr, i, op),
        OpKind::Exact => expr[i..].starts_with(op),
    }
}

fn word_at(expr: &str, i: usize, op: &str) -> bool {
    let rest = &expr[i..];
    if !rest.starts_with(op) {
        return false;
    }
    let before_ok = expr[..i]
        .chars()
        .next_back()
        .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
    let after = i + op.len();
    let after_ok = expr[after..]
        .chars()
        .next()
        .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
    before_ok && after_ok
}

/// The inside of a pair of parentheses that wraps the whole expression,
/// or `None` when the outer parentheses close earlier (`(a) or (b)`).
fn unwrap_parens(expr: &str) -> Option<&str> {
    let expr = expr.trim();
    if expr.len() < 2 || !expr.starts_with('(') || !expr.ends_with(')') {
        return None;
    }
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for (i, c) in expr.char_indices() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return if i + c.len_utf8() == expr.len() {
                        Some(expr[1..expr.len() - 1].trim())
                    } else {
                        None
                    };
                }
            }
            _ => {}
        }
    }
    None
}

/// Evaluate a Rhai expression that returns a boolean condition.
///
/// The scope is populated with `workload.*`, `vars.*`, and
/// `<step>.<field>` maps derived from the supplied `variables` map.
/// Three helper functions are registered: `eq(a, b)`, `ne(a, b)`,
/// `contains(haystack, needle)`.
pub fn evaluate_rhai_condition(code: &str, variables: &HashMap<String, String>) -> Result<bool> {
    let _profile = crate::profile::span(crate::profile::Phase::Conditions);
    let engine: &Engine = &RHAI_CONDITION_ENGINE;
    let mut scope = Scope::new();

    // workload.* -> scope.workload map.
    let mut workload_map = Map::new();
    for (key, value) in variables {
        if key.starts_with("workload.") {
            let short_key = key.strip_prefix("workload.").unwrap_or(key);
            workload_map.insert(short_key.to_string().into(), Dynamic::from(value.clone()));
        }
    }
    scope.push("workload", workload_map);

    // vars.* -> scope.vars map.
    let mut vars_map = Map::new();
    for (key, value) in variables {
        if key.starts_with("vars.") {
            let short_key = key.strip_prefix("vars.").unwrap_or(key);
            vars_map.insert(short_key.to_string().into(), Dynamic::from(value.clone()));
        }
    }
    scope.push("vars", vars_map);

    // <step>.<field> -> scope.<step> map.
    for (key, value) in variables {
        if !key.starts_with("workload.") && !key.starts_with("vars.") && key.contains('.') {
            let parts: Vec<&str> = key.splitn(2, '.').collect();
            if parts.len() == 2 {
                let step_name = parts[0];
                let field_name = parts[1];

                if !scope.contains(step_name) {
                    scope.push(step_name.to_string(), Map::new());
                }

                if let Some(step_map) = scope.get_mut(step_name) {
                    if let Some(map) = step_map.clone().try_cast::<Map>() {
                        let mut map = map;
                        map.insert(field_name.to_string().into(), Dynamic::from(value.clone()));
                        *step_map = Dynamic::from(map);
                    }
                }
            }
        }
    }

    let result = engine
        .eval_with_scope::<Dynamic>(&mut scope, code)
        .map_err(|e| anyhow::anyhow!("Rhai condition error: {}", e))?;

    if result.is_bool() {
        Ok(result.as_bool().unwrap_or(false))
    } else if result.is_int() {
        Ok(result.as_int().unwrap_or(0) != 0)
    } else if result.is_string() {
        let s = result.into_string().unwrap_or_default();
        Ok(!s.is_empty() && s != "false" && s != "0")
    } else {
        Ok(!result.is_unit())
    }
}

// ===========================================================================
// R-1.2 PR-2b — structured condition surface
//
// The CLI's `evaluate_condition` / `evaluate_rhai_condition` above work
// on template-style **strings** with a flat `HashMap<String, String>`
// variable map.  That matches how the CLI's tree walker calls into the
// YAML's `when:` / `if:` blocks.
//
// The worker (R-1.2 PR-2c/d) receives commands from NATS that carry
// **structured JSON** `case` / `when` blocks: each condition is a
// `{ left, op, right }` triple, and the worker evaluates them against
// `noetl_tools::context::ExecutionContext`.  The worker's pre-PR-2b
// inline implementation lived in `repos/worker/src/executor/case_evaluator.rs`
// (~437 LoC).  This module exposes the condition primitive so both
// binaries agree on operator semantics.
//
// The wrapper struct + Case/CaseAction control-flow types stay in the
// worker — they're tied to the worker's pull-loop dispatch semantics
// per § H.10.
// ===========================================================================

use noetl_tools::context::ExecutionContext as ToolsExecutionContext;
use noetl_tools::template::TemplateEngine;
use serde::{Deserialize, Serialize};

/// Operator for [`evaluate_structured_condition`].
///
/// Twelve variants matching the worker's pre-PR-2b inline operator
/// set.  Wire format: lowercase snake-case (`"eq"`, `"not_in"`, etc.).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Operator {
    /// Equality (`left == right`).
    #[default]
    Eq,
    /// Inequality (`left != right`).
    Ne,
    /// Greater than (numeric).
    Gt,
    /// Less than (numeric).
    Lt,
    /// Greater than or equal (numeric).
    Gte,
    /// Less than or equal (numeric).
    Lte,
    /// `left` (string) contains `right` (string).
    Contains,
    /// `left` (string) matches `right` (regex).
    Matches,
    /// `left` is truthy (right ignored).
    Truthy,
    /// `left` is falsy (right ignored).
    Falsy,
    /// `left` is an element of `right` (array).
    In,
    /// `left` is NOT an element of `right` (array).
    NotIn,
}

/// Structured condition the worker carries on its NATS command
/// envelopes.  Lifted from the worker's pre-PR-2b
/// `executor::case_evaluator::Condition`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Condition {
    /// Left-hand side value or variable reference.  Resolved against
    /// the context (variable lookup), against `result.<path>`
    /// (JSON-path navigation of the tool result), or as a literal
    /// string after template substitution.
    pub left: String,

    /// Operator.
    #[serde(default)]
    pub op: Operator,

    /// Right-hand side value.  May contain templates;
    /// [`evaluate_structured_condition`] renders them against the
    /// supplied context before applying the operator.
    #[serde(default)]
    pub right: Option<serde_json::Value>,
}

/// Evaluate a structured condition against `ctx` + optional tool
/// `result`.
///
/// Behaviour matches the worker's pre-PR-2b
/// `CaseEvaluator::evaluate_condition`:
///
/// - `condition.left` resolution order:
///   1. `"result"` → the supplied tool result (or `Null` if `None`).
///   2. `"result.<path>"` → JSON path navigation of the result.
///   3. Variable lookup via `ctx.get_variable(&left)`.
///   4. Template rendering via `TemplateEngine::render`.
///   5. Literal string.
/// - `condition.right` is template-rendered against `ctx` before use.
/// - Operator semantics match the worker's inline implementation.
///
/// This function is pure and synchronous — no I/O, no async.
pub fn evaluate_structured_condition(
    condition: &Condition,
    ctx: &ToolsExecutionContext,
    result: Option<&serde_json::Value>,
) -> Result<bool> {
    let _profile = crate::profile::span(crate::profile::Phase::Conditions);
    let template_engine = TemplateEngine::new();
    let left = resolve_value(&condition.left, ctx, result, &template_engine)?;
    let right = condition
        .right
        .as_ref()
        .map(|r| resolve_json_value(r, ctx, &template_engine))
        .transpose()?;

    match condition.op {
        Operator::Eq => Ok(left == right.unwrap_or(serde_json::Value::Null)),
        Operator::Ne => Ok(left != right.unwrap_or(serde_json::Value::Null)),
        Operator::Gt => compare_numeric(&left, &right, |a, b| a > b),
        Operator::Lt => compare_numeric(&left, &right, |a, b| a < b),
        Operator::Gte => compare_numeric(&left, &right, |a, b| a >= b),
        Operator::Lte => compare_numeric(&left, &right, |a, b| a <= b),
        Operator::Contains => {
            let left_str = left.as_str().unwrap_or("");
            let right_str = right.as_ref().and_then(|r| r.as_str()).unwrap_or("");
            Ok(left_str.contains(right_str))
        }
        Operator::Matches => {
            let left_str = left.as_str().unwrap_or("");
            let pattern = right.as_ref().and_then(|r| r.as_str()).unwrap_or("");
            let re = regex::Regex::new(pattern).map_err(|e| anyhow::anyhow!("Invalid regex: {}", e))?;
            Ok(re.is_match(left_str))
        }
        Operator::Truthy => Ok(is_truthy(&left)),
        Operator::Falsy => Ok(!is_truthy(&left)),
        Operator::In => {
            if let Some(serde_json::Value::Array(arr)) = &right {
                Ok(arr.contains(&left))
            } else {
                Ok(false)
            }
        }
        Operator::NotIn => {
            if let Some(serde_json::Value::Array(arr)) = &right {
                Ok(!arr.contains(&left))
            } else {
                Ok(true)
            }
        }
    }
}

/// Resolve a value reference to a JSON value.  See
/// [`evaluate_structured_condition`] for the resolution order.
fn resolve_value(
    value: &str,
    ctx: &ToolsExecutionContext,
    result: Option<&serde_json::Value>,
    template_engine: &TemplateEngine,
) -> Result<serde_json::Value> {
    if let Some(path) = value.strip_prefix("result.") {
        if let Some(res) = result {
            return Ok(json_path(res, path).cloned().unwrap_or(serde_json::Value::Null));
        }
        return Ok(serde_json::Value::Null);
    }

    if value == "result" {
        return Ok(result.cloned().unwrap_or(serde_json::Value::Null));
    }

    if let Some(var) = ctx.get_variable(value) {
        return Ok(var.clone());
    }

    if TemplateEngine::is_template(value) {
        let template_ctx = ctx.to_template_context();
        let rendered = template_engine
            .render(value, &template_ctx)
            .map_err(|e| anyhow::anyhow!(e))?;
        return Ok(serde_json::from_str(&rendered).unwrap_or(serde_json::json!(rendered)));
    }

    Ok(serde_json::json!(value))
}

/// Resolve a JSON value that might contain templates.
fn resolve_json_value(
    value: &serde_json::Value,
    ctx: &ToolsExecutionContext,
    template_engine: &TemplateEngine,
) -> Result<serde_json::Value> {
    let template_ctx = ctx.to_template_context();
    template_engine
        .render_value(value, &template_ctx)
        .map_err(|e| anyhow::anyhow!(e))
}

/// Navigate a JSON path (dot-delimited keys + optional numeric
/// indices for arrays).
fn json_path<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut current = value;
    for segment in path.split('.') {
        match current {
            serde_json::Value::Object(obj) => {
                current = obj.get(segment)?;
            }
            serde_json::Value::Array(arr) => {
                let idx: usize = segment.parse().ok()?;
                current = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(current)
}

/// Compare two JSON values numerically.
fn compare_numeric<F>(left: &serde_json::Value, right: &Option<serde_json::Value>, cmp: F) -> Result<bool>
where
    F: Fn(f64, f64) -> bool,
{
    let left_num = value_to_f64(left)?;
    let right_num = value_to_f64(right.as_ref().unwrap_or(&serde_json::Value::Null))?;
    Ok(cmp(left_num, right_num))
}

/// Check if a JSON value is truthy (empty / zero / false → falsy).
fn is_truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
    }
}

/// Convert a JSON value to f64.  Booleans become 0.0 / 1.0; nulls
/// become 0.0; strings parse via `FromStr`.
fn value_to_f64(value: &serde_json::Value) -> Result<f64> {
    match value {
        serde_json::Value::Number(n) => n.as_f64().ok_or_else(|| anyhow::anyhow!("Invalid number")),
        serde_json::Value::String(s) => s.parse().map_err(|_| anyhow::anyhow!("Cannot parse '{s}' as number")),
        serde_json::Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        serde_json::Value::Null => Ok(0.0),
        _ => Err(anyhow::anyhow!("Cannot convert {value:?} to number")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// noetl/cli#76 — a true `when:` arc fired only about half the time.
    ///
    /// The arc order was never the problem (arcs are a `Vec`, first match
    /// wins). The CONDITION was: variable substitution iterated a `HashMap`,
    /// whose order is randomised per instance, and each step was a naive
    /// substring `replace`. With `status` and `status_code` in scope:
    ///
    ///   status_code first ->  `200 == "200"`      -> true
    ///   status      first ->  `ok_code == "200"`  -> false
    ///
    /// Measured 858/1142 over 2000 constructions before the fix.
    ///
    /// Run enough times that the pre-fix code cannot pass by luck: at ~43%
    /// per-iteration failure, 200 iterations leave a false-pass probability
    /// around 0.57^200, which is nil.
    #[test]
    fn overlapping_variable_names_evaluate_deterministically() {
        for i in 0..200 {
            let mut vars = HashMap::new();
            vars.insert("status".to_string(), "ok".to_string());
            vars.insert("status_code".to_string(), "200".to_string());
            assert!(
                evaluate_condition("{{ status_code == \"200\" }}", &vars).unwrap(),
                "iteration {i}: the longer name must always win, or the arc fires at random"
            );
        }
    }

    /// noetl/ai-meta#231 — a boolean renders Python-style, so a false guard
    /// arrived as `"False"`.  The old check was case-sensitive against the
    /// lowercase literal, so the arc fired anyway: deterministically wrong,
    /// every time, in the direction that silently runs work it should not.
    #[test]
    fn a_python_style_false_is_falsy() {
        let mut vars = HashMap::new();
        vars.insert("flag".to_string(), "False".to_string());
        assert!(
            !evaluate_condition("{{ flag }}", &vars).unwrap(),
            "a rendered `False` must be falsy — this fired the arc before #231"
        );
        vars.insert("flag".to_string(), "True".to_string());
        assert!(evaluate_condition("{{ flag }}", &vars).unwrap());
    }

    /// Aligned with the server's falsy set, so one playbook cannot take a
    /// different branch under `--runtime local` than on a cluster.
    #[test]
    fn the_falsy_set_matches_the_server() {
        for falsy in [
            "", "false", "False", "FALSE", "0", "no", "none", "None", "null", "off", "{}", "[]",
        ] {
            let mut vars = HashMap::new();
            vars.insert("v".to_string(), falsy.to_string());
            assert!(
                !evaluate_condition("{{ v }}", &vars).unwrap(),
                "{falsy:?} must be falsy, as it is in orchestrate-core"
            );
        }
        for truthy in ["true", "True", "1", "yes", "ok", "req-123"] {
            let mut vars = HashMap::new();
            vars.insert("v".to_string(), truthy.to_string());
            assert!(
                evaluate_condition("{{ v }}", &vars).unwrap(),
                "{truthy:?} must be truthy"
            );
        }
    }

    /// The prefix must still resolve on its own — the fix orders the
    /// substitution, it does not drop the shorter key.
    #[test]
    fn the_shorter_name_still_substitutes() {
        let mut vars = HashMap::new();
        vars.insert("status".to_string(), "ok".to_string());
        vars.insert("status_code".to_string(), "200".to_string());
        for _ in 0..50 {
            assert!(evaluate_condition("{{ status == \"ok\" }}", &vars).unwrap());
        }
    }

    /// Three-way overlap, so the ordering is a total order and not a lucky
    /// pairwise swap.
    #[test]
    fn a_three_way_overlap_is_stable() {
        let mut vars = HashMap::new();
        vars.insert("a".to_string(), "1".to_string());
        vars.insert("ab".to_string(), "2".to_string());
        vars.insert("abc".to_string(), "3".to_string());
        for _ in 0..200 {
            assert!(evaluate_condition("{{ abc == \"3\" }}", &vars).unwrap());
            assert!(evaluate_condition("{{ ab == \"2\" }}", &vars).unwrap());
            assert!(evaluate_condition("{{ a == \"1\" }}", &vars).unwrap());
        }
    }

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    /// Codex r3: with workload keys bound bare (server shape), a key named
    /// `a` or `n` must not rewrite the `a` in `and`, the `n` in `not in`, a
    /// longer name that merely contains it, or text inside a quoted literal.
    #[test]
    fn only_whole_identifiers_outside_quotes_are_substituted() {
        let v = vars(&[
            ("a", "false"),
            ("b", "false"),
            ("n", "x"),
            ("workload.a", "false"),
            ("workload.b", "true"),
        ]);
        assert!(!evaluate_condition(r#"{{ workload.a == "true" and workload.b == "true" }}"#, &v).unwrap());
        assert!(evaluate_condition(r#"{{ workload.a == "true" or workload.b == "true" }}"#, &v).unwrap());
        assert!(!evaluate_condition(r#"{{ a == "true" and b == "false" }}"#, &v).unwrap());
        assert!(evaluate_condition(r#"{{ n not in ["a", "b"] }}"#, &v).unwrap());
        assert!(evaluate_condition(r#"{{ "a and b" == "a and b" }}"#, &v).unwrap());
        assert!(
            evaluate_condition(r#"{{ banana == banana }}"#, &v).unwrap(),
            "unknown names stay as written"
        );
        assert_eq!(
            substitute_variables(r#"a == 'a' and ab"#, &v).unwrap(),
            r#""false" == 'a' and ab"#
        );
    }

    /// Codex r3 (ruling 4), r5 #3: `<`, `>`, `<=`, `>=` are not evaluated
    /// locally, so inside a `{{ ... }}` expression every unquoted one, spaced
    /// or compact, is a loud error instead of a silently-true truthy check.
    /// Inside string literals they are data.  Raw text that is not a template
    /// (a rendered value such as `<html>`) is markup unless the operator
    /// stands alone between spaces.
    #[test]
    fn relational_operators_are_refused_loudly() {
        let v = vars(&[("n", "3")]);
        for expr in [
            "{{ n > 5 }}",
            "{{ n >= 5 }}",
            "{{ n < 5 }}",
            "{{ n <= 5 }}",
            "{{ n == 'x' and n > 1 }}",
            "{{ n>5 }}",
            "{{ n>=5 }}",
            "{{ n<5 }}",
            "{{ n<=5 }}",
            "{{n>5}}",
            "{{ n == 'x' or n>1 }}",
            "{{ (n)>(1) }}",
            "{{ n >5 }}",
            "{{ n< 5 }}",
            "n > 5",
        ] {
            let err = evaluate_condition(expr, &v).unwrap_err().to_string();
            assert!(err.contains("relational operator"), "{expr}: {err}");
            assert!(err.contains("--runtime distributed"), "{expr}: {err}");
        }
        // Quoted operators are string data, in either quote kind.
        assert!(!evaluate_condition("{{ n == '>' }}", &v).unwrap());
        assert!(!evaluate_condition(r#"{{ n == ">=" }}"#, &v).unwrap());
        assert!(evaluate_condition("{{ 'a > b' == 'a > b' }}", &v).unwrap());
        assert!(evaluate_condition("{{ 'a>b' == 'a>b' }}", &v).unwrap());
        assert!(evaluate_condition(r#"{{ "<b>" in "<b>x</b>" }}"#, &v).unwrap());
        // Raw, non-template text keeps the markup tolerance.
        assert!(evaluate_condition("<html>", &v).unwrap());
    }

    /// Review r8 #1: raw (non-`{{ }}`) compact comparisons are refused like
    /// the spaced ones: a clause that is exactly `<operand><op><operand>`.
    #[test]
    fn raw_compact_relational_operators_are_refused() {
        let v = vars(&[("n", "3"), ("a", "x"), ("b", "y")]);
        for (expr, op) in [
            ("n>5", ">"),
            ("n>=5", ">="),
            ("n<5", "<"),
            ("n<=5", "<="),
            ("a<b", "<"),
            ("n >5", ">"),
            ("n< 5", "<"),
            ("n>-1", ">"),
            ("n>1.5", ">"),
            ("workload.n>=5", ">="),
            ("'a'<'b'", "<"),
            ("(n>5)", ">"),
            ("not n>5", ">"),
            ("n == '3' and n>1", ">"),
            ("n == 'x' or (n<1)", "<"),
        ] {
            let err = evaluate_condition(expr, &v).unwrap_err().to_string();
            assert!(err.contains(&format!("relational operator `{op}`")), "{expr}: {err}");
            assert!(err.contains("--runtime distributed"), "{expr}: {err}");
        }
    }

    /// Review r8 #1: raw rendered markup and quoted operators stay data.
    #[test]
    fn raw_markup_and_quoted_operators_are_not_relational() {
        let v = vars(&[("n", "3")]);
        for expr in [
            "<html>",
            "<b>x</b>",
            "x<br>",
            "a<b>c",
            "<p>or</p>",
            "<div class='a'>",
            "'n>5'",
            r#""a<b""#,
            "n == 'a<b'",
            r#""<b>" in "<b>x</b>""#,
            "n<",
            ">5",
        ] {
            assert!(
                compact_relational_clause(expr).is_none(),
                "{expr} must not be read as a comparison"
            );
            assert!(evaluate_condition(expr, &v).is_ok(), "{expr}");
        }
        assert!(evaluate_condition("<b>x</b>", &v).unwrap());
        assert!(!evaluate_condition("n == 'a<b'", &v).unwrap());
        assert!(evaluate_condition(r#""<b>" in "<b>x</b>""#, &v).unwrap());
    }

    /// Review r5 #4: a substituted value is data.  Quotes inside it cannot
    /// close the literal and inject `or true` (minijinja treats the value as
    /// data too); a value with both quote kinds is refused, not guessed.
    #[test]
    fn substituted_values_cannot_inject_condition_syntax() {
        let v = vars(&[
            ("flag", "'x' or true"),
            ("dq", r#""x" or true"#),
            ("both", r#"it's "x""#),
            ("plain", "expected"),
        ]);
        assert!(!evaluate_condition("{{ flag == 'expected' }}", &v).unwrap());
        assert!(!evaluate_condition(r#"{{ dq == "expected" }}"#, &v).unwrap());
        assert!(evaluate_condition(r#"{{ flag == "'x' or true" }}"#, &v).unwrap());
        assert!(evaluate_condition(r#"{{ dq == '"x" or true' }}"#, &v).unwrap());
        assert!(!evaluate_condition("{{ flag != flag }}", &v).unwrap());
        assert!(evaluate_condition("{{ plain == 'expected' }}", &v).unwrap());
        assert!(evaluate_condition("{{ 'or' in flag }}", &v).unwrap());
        assert_eq!(substitute_variables("flag", &v).unwrap(), r#""'x' or true""#);
        assert_eq!(substitute_variables("dq", &v).unwrap(), r#"'"x" or true'"#);

        let err = evaluate_condition("{{ both == 'x' }}", &v).unwrap_err().to_string();
        assert!(
            err.contains("value of `both` contains both a single and a double quote"),
            "{err}"
        );
        assert!(!err.contains("it's"), "the value itself is not echoed: {err}");
        // A name that is not referenced is never quoted, so it cannot fail.
        assert!(evaluate_condition("{{ plain == 'expected' }}", &v).unwrap());
    }

    /// Review r9 #1: a guard is rendered once.  A rendered value that names
    /// another variable is data (the server renders `{{ a }}` to the string
    /// `b`, which is truthy), never substituted a second time.
    #[test]
    fn guards_are_rendered_exactly_once() {
        let v = vars(&[
            ("a", "b"),
            ("b", "false"),
            ("workload.a", "b"),
            ("workload.b", "false"),
            ("s", "fetch"),
            ("fetch", "false"),
        ]);
        let none = HashMap::new();
        for guard in ["{{ a }}", "{{ workload.a }}", "{{ s }}", "  {{ a }}  "] {
            assert!(evaluate_guard(guard, &v, &none).unwrap(), "{guard}");
        }
        assert!(!evaluate_guard("{{ b }}", &v, &none).unwrap());
        // Expressions the renderer leaves alone substitute identifiers once.
        assert!(evaluate_guard("{{ a == 'b' }}", &v, &none).unwrap());
        assert!(!evaluate_guard("{{ a == 'false' }}", &v, &none).unwrap());
        assert!(evaluate_guard("{{a}}", &v, &none).unwrap());
        // Step results render once too.
        let results = vars(&[("prev", "b")]);
        assert!(evaluate_guard("{{ prev.result }}", &v, &results).unwrap());
        // Raw (non-template) conditions keep the earlier rules.
        assert!(!evaluate_guard("b", &v, &none).unwrap());
        assert!(evaluate_guard("a == 'b'", &v, &none).unwrap());
        let err = evaluate_guard("n>5", &v, &none).unwrap_err().to_string();
        assert!(err.contains("relational operator `>`"), "{err}");
        // A whole-token guard is a plain value: no quoting needed.
        let q = vars(&[("both", r#"it's "x""#)]);
        assert!(evaluate_guard("{{ both }}", &q, &none).unwrap());
    }

    /// Review r10 #2: a guard mixing template tokens with text follows the
    /// server (orchestrate-core `evaluate_condition`): the whole string is
    /// rendered and the rendered TEXT is checked for truthiness.  The
    /// comparison outside the braces is never evaluated.
    #[test]
    fn mixed_template_guards_follow_server_render_then_truthiness() {
        let v = vars(&[("a", "b"), ("b", "false"), ("e", ""), ("z", "0")]);
        let none = HashMap::new();
        // Server: `b == 'false'`, `b == 'b'`, `b == b`, `b > 5`: non-empty, true.
        for guard in [
            "{{ a }} == 'false'",
            "{{ a }} == 'b'",
            "{{ a }} == b",
            "{{ a }} > 5",
            "{{ b }} == 'true'",
            "{{ b }} and {{ b }}",
        ] {
            assert!(is_mixed_template_guard(guard), "{guard}");
            assert!(evaluate_guard(guard, &v, &none).unwrap(), "{guard}");
        }
        // Rendered text that is falsy as a whole: false, as on the server.
        assert!(!evaluate_guard("{{ e }}{{ e }}", &v, &none).unwrap());
        assert!(!evaluate_guard("{{ e }} {{ z }}", &v, &none).unwrap(), "`0` after trim");
        assert!(!evaluate_guard("{{ b }}{{ e }}", &v, &none).unwrap());
        // A value with quotes is data in rendered text, never an error.
        let q = vars(&[("flag", "'x' or true"), ("both", r#"it's "x""#)]);
        assert!(evaluate_guard("{{ flag }} == 'expected'", &q, &none).unwrap());
        assert!(evaluate_guard("{{ both }} == 'x'", &q, &none).unwrap());
        // An expression token renders its value: `true` here, non-empty text.
        assert!(evaluate_guard("{{ a == 'b' }}{{ e }}", &v, &none).unwrap());
        // Whole-token guards are not mixed.
        for guard in ["{{ a }}", "  {{ a == 'b' }} ", "a == 'b'"] {
            assert!(!is_mixed_template_guard(guard), "{guard}");
        }
    }

    /// Review r12 #1: a completed step named `steps` / `steps.x` does not bind
    /// `steps.result` / `steps.x.result`; with no namespace entry the guard
    /// is undefined (false), as on the server.
    #[test]
    fn steps_namespace_guard_is_not_bound_by_a_step_named_steps() {
        let none = vars(&[]);
        let results = vars(&[("steps", "done"), ("steps.x", "done")]);
        for guard in [
            "{{ steps.result }}",
            "{{ steps.x.result }}",
            "{{ steps.result }}{{ steps.x.result }}",
        ] {
            assert!(!evaluate_guard(guard, &none, &results).unwrap(), "{guard}");
        }
        // The namespace entry, when present, still wins.
        let v = vars(&[("steps.result", "yes")]);
        assert!(evaluate_guard("{{ steps.result }}", &v, &results).unwrap());
    }

    /// Review r11 #1 (owner decision): an unbound name in a guard is undefined,
    /// which the server renders as `""`: false, whole token or mixed.
    #[test]
    fn unbound_guard_names_are_undefined_like_the_server() {
        let v = vars(&[("t", "yes"), ("f", "false"), ("o.k", "1")]);
        let results = vars(&[("prev", "done")]);
        for guard in [
            "{{ missing }}",
            "{{missing}}",
            "{{ missing.x }}",
            "{{ o.k.deeper }}",
            "{{ nope.result }}",
            "{{ _x.y_1.0 }}",
        ] {
            assert!(!evaluate_guard(guard, &v, &results).unwrap(), "{guard}");
        }
        // Mixed: the undefined token renders "".
        assert!(!evaluate_guard("{{ missing }}{{ missing.x }}", &v, &results).unwrap());
        assert!(!evaluate_guard(" {{ missing }} {{ f }} ", &v, &results).unwrap());
        assert!(evaluate_guard("{{ missing }}{{ t }}", &v, &results).unwrap());
        assert!(
            evaluate_guard("{{ missing }} == ''", &v, &results).unwrap(),
            "text stays"
        );
        // Bound values are unchanged, truthy and falsy.
        assert!(evaluate_guard("{{ t }}", &v, &results).unwrap());
        assert!(!evaluate_guard("{{ f }}", &v, &results).unwrap());
        assert!(evaluate_guard("{{t}}", &v, &results).unwrap());
        assert!(evaluate_guard("{{ o.k }}", &v, &results).unwrap());
        assert!(evaluate_guard("{{ prev.result }}", &v, &results).unwrap());
        // Literals are not names.
        assert!(evaluate_guard("{{ true }}", &v, &results).unwrap());
        assert!(evaluate_guard("{{ True }}", &v, &results).unwrap());
        assert!(!evaluate_guard("{{ false }}", &v, &results).unwrap());
        assert!(!evaluate_guard("{{ none }}", &v, &results).unwrap());
        // Expressions keep their rules; raw (non-template) text too.
        assert!(!evaluate_guard("{{ missing == 'x' }}", &v, &results).unwrap());
        assert!(evaluate_guard("{{ 1 == 1 }}", &v, &results).unwrap());
        assert!(
            evaluate_guard("missing", &v, &results).unwrap(),
            "raw bare identifier: as before"
        );
        assert!(!evaluate_guard("f", &v, &results).unwrap());
    }

    #[test]
    fn evaluate_condition_equality() {
        let v = HashMap::new();
        assert!(evaluate_condition("'test' == 'test'", &v).unwrap());
        assert!(!evaluate_condition("'test' == 'other'", &v).unwrap());
    }

    #[test]
    fn evaluate_condition_inequality() {
        let v = HashMap::new();
        assert!(evaluate_condition("'test' != 'other'", &v).unwrap());
        assert!(!evaluate_condition("'test' != 'test'", &v).unwrap());
    }

    #[test]
    fn evaluate_condition_in_operator() {
        let v = HashMap::new();
        assert!(evaluate_condition("'foo' in 'foobar'", &v).unwrap());
        assert!(!evaluate_condition("'baz' in 'foobar'", &v).unwrap());
    }

    #[test]
    fn evaluate_condition_substitutes_variables() {
        let v = vars(&[("workload.action", "deploy")]);
        assert!(evaluate_condition("workload.action == 'deploy'", &v).unwrap());
        assert!(!evaluate_condition("workload.action == 'undeploy'", &v).unwrap());
    }

    /// noetl/cli#112 — a compound `when:` fired when it was false.
    ///
    /// `evaluate_condition` only understood a single `==` / `!=` / `in`.
    /// `false == "true" and false == "true"` splits into three pieces on
    /// `==`, misses every comparison arm, and falls through to the truthy
    /// check. The leftover string is not the literal `"false"`, so the arc
    /// fired. Same for `or` of two false operands. A single comparison of
    /// the same operands was already correct.
    #[test]
    fn compound_and_of_two_false_operands_is_false() {
        let v = vars(&[("workload.a", "false"), ("workload.b", "false")]);
        assert!(
            !evaluate_condition(r#"{{ workload.a == "true" and workload.b == "true" }}"#, &v).unwrap(),
            "false and false must not fire the arc (noetl/cli#112)"
        );
    }

    #[test]
    fn compound_or_of_two_false_operands_is_false() {
        let v = vars(&[("workload.a", "false"), ("workload.b", "false")]);
        assert!(
            !evaluate_condition(r#"{{ workload.a == "true" or workload.b == "true" }}"#, &v).unwrap(),
            "false or false must not fire the arc (noetl/cli#112)"
        );
    }

    #[test]
    fn compound_and_is_true_only_when_both_operands_are() {
        let both = vars(&[("workload.a", "true"), ("workload.b", "true")]);
        assert!(evaluate_condition(r#"{{ workload.a == "true" and workload.b == "true" }}"#, &both).unwrap());
        let left = vars(&[("workload.a", "true"), ("workload.b", "false")]);
        assert!(!evaluate_condition(r#"{{ workload.a == "true" and workload.b == "true" }}"#, &left).unwrap());
        let right = vars(&[("workload.a", "false"), ("workload.b", "true")]);
        assert!(!evaluate_condition(r#"{{ workload.a == "true" and workload.b == "true" }}"#, &right).unwrap());
    }

    #[test]
    fn compound_or_is_true_when_either_operand_is() {
        let left = vars(&[("workload.a", "true"), ("workload.b", "false")]);
        assert!(evaluate_condition(r#"{{ workload.a == "true" or workload.b == "true" }}"#, &left).unwrap());
        let right = vars(&[("workload.a", "false"), ("workload.b", "true")]);
        assert!(evaluate_condition(r#"{{ workload.a == "true" or workload.b == "true" }}"#, &right).unwrap());
    }

    /// `and` binds tighter than `or`, matching Jinja / Python. The
    /// parenthesised form is the control that grouping actually overrides
    /// that precedence — without it, `true or false and false` is true.
    #[test]
    fn and_binds_tighter_than_or_and_parens_group() {
        let v = vars(&[("workload.a", "false"), ("workload.b", "true"), ("workload.c", "false")]);
        assert!(
            !evaluate_condition(
                r#"{{ workload.a == "true" or workload.b == "true" and workload.c == "true" }}"#,
                &v
            )
            .unwrap(),
            "false or (true and false) is false"
        );
        let v = vars(&[("workload.a", "true"), ("workload.b", "false"), ("workload.c", "false")]);
        assert!(
            evaluate_condition(
                r#"{{ workload.a == "true" or workload.b == "true" and workload.c == "true" }}"#,
                &v
            )
            .unwrap(),
            "true or (false and false) is true"
        );
        let v = vars(&[("workload.a", "true"), ("workload.b", "false"), ("workload.c", "false")]);
        assert!(
            !evaluate_condition(
                r#"{{ (workload.a == "true" or workload.b == "true") and workload.c == "true" }}"#,
                &v
            )
            .unwrap(),
            "(true or false) and false is false"
        );
    }

    #[test]
    fn a_quoted_and_is_not_an_operator() {
        let v = vars(&[("workload.msg", "land and sea")]);
        assert!(evaluate_condition(r#"{{ workload.msg == "land and sea" }}"#, &v).unwrap());
        assert!(!evaluate_condition(r#"{{ workload.msg == "land or sea" }}"#, &v).unwrap());
        // The same value on one side of a real compound must stay data.
        let v = vars(&[("workload.msg", "land and sea"), ("workload.a", "false")]);
        assert!(!evaluate_condition(r#"{{ workload.msg == "land and sea" and workload.a == "true" }}"#, &v).unwrap());
        let v = vars(&[("workload.msg", "land and sea"), ("workload.a", "true")]);
        assert!(evaluate_condition(r#"{{ workload.msg == "land and sea" and workload.a == "true" }}"#, &v).unwrap());
    }

    #[test]
    fn compound_inequality_and_in_follow_the_same_rule() {
        let both_no = vars(&[("workload.a", "no"), ("workload.b", "no")]);
        assert!(evaluate_condition(r#"{{ workload.a != "yes" and workload.b != "yes" }}"#, &both_no).unwrap());
        let one_yes = vars(&[("workload.a", "yes"), ("workload.b", "no")]);
        assert!(!evaluate_condition(r#"{{ workload.a != "yes" and workload.b != "yes" }}"#, &one_yes).unwrap());
        let v = vars(&[("workload.a", "no"), ("workload.b", "no")]);
        assert!(!evaluate_condition(r#"'yes' in workload.a and 'yes' in workload.b"#, &v).unwrap());
        let v = vars(&[("workload.a", "yes please"), ("workload.b", "yes")]);
        assert!(evaluate_condition(r#"'yes' in workload.a and 'yes' in workload.b"#, &v).unwrap());
    }

    /// The single-comparison control from noetl/cli#112: the same operands
    /// without `and` already stayed dark. The compound fix must leave that
    /// path alone.
    #[test]
    fn a_single_comparison_of_the_same_operands_stays_false() {
        let v = vars(&[("workload.a", "false"), ("workload.b", "false")]);
        assert!(!evaluate_condition(r#"{{ workload.a == "true" }}"#, &v).unwrap());
    }

    /// Follow-up to noetl/cli#119: unary `not` used to fall through to the
    /// truthy check, so `not true` was the string "not true" and evaluated true.
    #[test]
    fn unary_not_negates_a_clause() {
        let v = HashMap::new();
        assert!(!evaluate_condition("not true", &v).unwrap());
        assert!(evaluate_condition("not false", &v).unwrap());
        assert!(evaluate_condition("not 0", &v).unwrap());
        assert!(evaluate_condition("{{ not false }}", &v).unwrap());
        assert!(!evaluate_condition("not not false", &v).unwrap());
        assert!(evaluate_condition("not not true", &v).unwrap());

        let v = vars(&[("workload.flag", "false")]);
        assert!(evaluate_condition("{{ not workload.flag }}", &v).unwrap());
        let v = vars(&[("workload.flag", "true")]);
        assert!(!evaluate_condition("{{ not workload.flag }}", &v).unwrap());

        // Comparisons bind tighter than `not`: `not a == b` is `not (a == b)`.
        let v = vars(&[("workload.a", "true")]);
        assert!(!evaluate_condition(r#"{{ not workload.a == "true" }}"#, &v).unwrap());
        assert!(evaluate_condition(r#"{{ not workload.a == "false" }}"#, &v).unwrap());

        // `not` binds tighter than `and` / `or`.
        let v = vars(&[("workload.a", "true"), ("workload.b", "true")]);
        assert!(
            !evaluate_condition(r#"{{ not workload.a == "true" and workload.b == "true" }}"#, &v).unwrap(),
            "(not true) and true is false"
        );
        let v = vars(&[("workload.a", "false"), ("workload.b", "false")]);
        assert!(
            evaluate_condition(r#"{{ not workload.a == "true" or workload.b == "true" }}"#, &v).unwrap(),
            "(not false) or false is true"
        );

        // Parentheses let `not` wrap a compound.
        let v = vars(&[("workload.a", "false"), ("workload.b", "false")]);
        assert!(evaluate_condition(r#"{{ not (workload.a == "true" or workload.b == "true") }}"#, &v).unwrap());
        let v = vars(&[("workload.a", "true"), ("workload.b", "false")]);
        assert!(!evaluate_condition(r#"{{ not (workload.a == "true" or workload.b == "true") }}"#, &v).unwrap());
    }

    /// `note` / `nothing` must not be read as unary `not`.
    #[test]
    fn not_is_only_recognized_as_a_word() {
        let v = vars(&[("note", "true")]);
        assert!(evaluate_condition("{{ note }}", &v).unwrap());
        let v = vars(&[("nothing", "false")]);
        assert!(!evaluate_condition("{{ nothing }}", &v).unwrap());
    }

    /// Follow-up to noetl/cli#119: `x not in [...]` was parsed as `in` of `x not`.
    #[test]
    fn not_in_excludes_membership_in_a_list() {
        let admin = vars(&[("workload.role", "admin")]);
        let guest = vars(&[("workload.role", "guest")]);
        assert!(!evaluate_condition(r#"{{ workload.role not in ["admin", "ops"] }}"#, &admin).unwrap());
        assert!(evaluate_condition(r#"{{ workload.role not in ["admin", "ops"] }}"#, &guest).unwrap());
        assert!(evaluate_condition(r#"{{ workload.role in ["admin", "ops"] }}"#, &admin).unwrap());
        assert!(!evaluate_condition(r#"{{ workload.role in ["admin", "ops"] }}"#, &guest).unwrap());

        // Unquoted list items, and a substituted list value.
        assert!(evaluate_condition(r#"{{ workload.role not in [viewer, guest] }}"#, &admin).unwrap());
        let listed = vars(&[("workload.role", "admin"), ("workload.roles", "[admin, ops]")]);
        assert!(!evaluate_condition(r#"{{ workload.role not in workload.roles }}"#, &listed).unwrap());
        let listed = vars(&[("workload.role", "guest"), ("workload.roles", "[admin, ops]")]);
        assert!(evaluate_condition(r#"{{ workload.role not in workload.roles }}"#, &listed).unwrap());

        // String haystack: `not in` is the negation of substring `in`.
        let v = HashMap::new();
        assert!(evaluate_condition("'z' not in 'abc'", &v).unwrap());
        assert!(!evaluate_condition("'a' not in 'abc'", &v).unwrap());
        assert!(evaluate_condition("'foo' in 'foobar'", &v).unwrap());
    }

    /// Follow-up to noetl/cli#119: a literal quoted `and` / `or` must not
    /// split the clause, even when the words were not introduced by substitution.
    #[test]
    fn a_literal_quoted_and_is_not_an_operator() {
        let v = vars(&[("name", "a and b")]);
        assert!(evaluate_condition(r#"{{ name == "a and b" }}"#, &v).unwrap());
        assert!(!evaluate_condition(r#"{{ name == "a or b" }}"#, &v).unwrap());
        let v = vars(&[("name", "a")]);
        assert!(!evaluate_condition(r#"{{ name == "a and b" }}"#, &v).unwrap());
        let v = vars(&[("name", "a and b")]);
        assert!(evaluate_condition(r#"{{ name == 'a and b' or name == 'c' }}"#, &v).unwrap());
        assert!(!evaluate_condition(r#"{{ name == "a and b" and name == "c" }}"#, &v).unwrap());
        // `==` itself must also be quote-aware, so a value containing `==` is data.
        let v = vars(&[("name", "a==b")]);
        assert!(evaluate_condition(r#"{{ name == "a==b" }}"#, &v).unwrap());
    }

    /// `and` / `or` inside a bracketed list are data, not clause separators.
    #[test]
    fn and_or_inside_brackets_are_not_operators() {
        let sea = vars(&[("workload.msg", "land and sea")]);
        let sky = vars(&[("workload.msg", "sky")]);
        let other = vars(&[("workload.msg", "other")]);
        assert!(evaluate_condition(r#"{{ workload.msg in ["land and sea", "sky"] }}"#, &sea).unwrap());
        assert!(evaluate_condition(r#"{{ workload.msg in ["land and sea", "sky"] }}"#, &sky).unwrap());
        assert!(!evaluate_condition(r#"{{ workload.msg in ["land and sea", "sky"] }}"#, &other).unwrap());
        assert!(!evaluate_condition(r#"{{ workload.msg not in ["land and sea", "sky"] }}"#, &sea).unwrap());
        assert!(evaluate_condition(r#"{{ workload.msg not in ["land and sea", "sky"] }}"#, &other).unwrap());
        // A comma inside a quoted list item must not split the item.
        let v = vars(&[("workload.msg", "a, b")]);
        assert!(evaluate_condition(r#"{{ workload.msg in ["a, b", "c"] }}"#, &v).unwrap());
    }

    #[test]
    fn evaluate_rhai_condition_workload_field() {
        let v = vars(&[("workload.count", "5")]);
        assert!(evaluate_rhai_condition("workload.count == \"5\"", &v).unwrap());
        assert!(!evaluate_rhai_condition("workload.count == \"6\"", &v).unwrap());
    }

    #[test]
    fn evaluate_rhai_condition_helpers() {
        let v = vars(&[("workload.action", "DEPLOY")]);
        assert!(evaluate_rhai_condition("eq(workload.action, \"DEPLOY\")", &v).unwrap());
        assert!(evaluate_rhai_condition("contains(workload.action, \"DEP\")", &v).unwrap());
    }

    /// The shared engine carries nothing from one condition to the next: a
    /// variable or function a script defines is gone on the next call, and
    /// the helpers stay registered.
    #[test]
    fn shared_rhai_engine_keeps_no_state_between_conditions() {
        let v = vars(&[("workload.n", "1")]);
        assert!(evaluate_rhai_condition("let leaked = 1; fn f() { true } f()", &v).unwrap());
        assert!(
            evaluate_rhai_condition("leaked == 1", &v).is_err(),
            "a script variable must not persist"
        );
        assert!(
            evaluate_rhai_condition("f()", &v).is_err(),
            "a script function must not persist"
        );
        assert!(evaluate_rhai_condition("ne(workload.n, \"2\")", &v).unwrap());
    }

    // ---- R-1.2 PR-2b — structured condition tests --------------------

    fn tools_ctx_with(pairs: &[(&str, serde_json::Value)]) -> ToolsExecutionContext {
        let mut ctx = ToolsExecutionContext::default();
        for (k, v) in pairs {
            ctx.set_variable(*k, v.clone());
        }
        ctx
    }

    #[test]
    fn structured_eq_against_variable() {
        let ctx = tools_ctx_with(&[("status", serde_json::json!("success"))]);
        let cond = Condition {
            left: "status".into(),
            op: Operator::Eq,
            right: Some(serde_json::json!("success")),
        };
        assert!(evaluate_structured_condition(&cond, &ctx, None).unwrap());
        let cond_fail = Condition {
            left: "status".into(),
            op: Operator::Eq,
            right: Some(serde_json::json!("failed")),
        };
        assert!(!evaluate_structured_condition(&cond_fail, &ctx, None).unwrap());
    }

    #[test]
    fn structured_ne_inverts_eq() {
        let ctx = tools_ctx_with(&[("status", serde_json::json!("ok"))]);
        let cond = Condition {
            left: "status".into(),
            op: Operator::Ne,
            right: Some(serde_json::json!("error")),
        };
        assert!(evaluate_structured_condition(&cond, &ctx, None).unwrap());
    }

    #[test]
    fn structured_numeric_comparisons() {
        let ctx = tools_ctx_with(&[("count", serde_json::json!(10))]);
        for (op, rhs, expected) in [
            (Operator::Gt, 5, true),
            (Operator::Gt, 10, false),
            (Operator::Gte, 10, true),
            (Operator::Lt, 100, true),
            (Operator::Lte, 10, true),
        ] {
            let cond = Condition {
                left: "count".into(),
                op,
                right: Some(serde_json::json!(rhs)),
            };
            assert_eq!(
                evaluate_structured_condition(&cond, &ctx, None).unwrap(),
                expected,
                "op {:?} vs {} expected {}",
                cond.op,
                rhs,
                expected
            );
        }
    }

    #[test]
    fn structured_contains_matches_strings() {
        let ctx = tools_ctx_with(&[("msg", serde_json::json!("hello world"))]);
        let cond = Condition {
            left: "msg".into(),
            op: Operator::Contains,
            right: Some(serde_json::json!("world")),
        };
        assert!(evaluate_structured_condition(&cond, &ctx, None).unwrap());
        let cond_no = Condition {
            left: "msg".into(),
            op: Operator::Contains,
            right: Some(serde_json::json!("zzz")),
        };
        assert!(!evaluate_structured_condition(&cond_no, &ctx, None).unwrap());
    }

    #[test]
    fn structured_matches_regex() {
        let ctx = tools_ctx_with(&[("user", serde_json::json!("alice@example.com"))]);
        let cond = Condition {
            left: "user".into(),
            op: Operator::Matches,
            right: Some(serde_json::json!(r"^\w+@\w+\.com$")),
        };
        assert!(evaluate_structured_condition(&cond, &ctx, None).unwrap());
    }

    #[test]
    fn structured_truthy_falsy() {
        let ctx = tools_ctx_with(&[
            ("on", serde_json::json!(true)),
            ("zero", serde_json::json!(0)),
            ("empty", serde_json::json!("")),
            ("nonempty", serde_json::json!("x")),
        ]);
        let truthy_on = Condition {
            left: "on".into(),
            op: Operator::Truthy,
            right: None,
        };
        assert!(evaluate_structured_condition(&truthy_on, &ctx, None).unwrap());
        let falsy_zero = Condition {
            left: "zero".into(),
            op: Operator::Falsy,
            right: None,
        };
        assert!(evaluate_structured_condition(&falsy_zero, &ctx, None).unwrap());
        let falsy_empty = Condition {
            left: "empty".into(),
            op: Operator::Falsy,
            right: None,
        };
        assert!(evaluate_structured_condition(&falsy_empty, &ctx, None).unwrap());
        let truthy_x = Condition {
            left: "nonempty".into(),
            op: Operator::Truthy,
            right: None,
        };
        assert!(evaluate_structured_condition(&truthy_x, &ctx, None).unwrap());
    }

    #[test]
    fn structured_in_and_not_in() {
        let ctx = tools_ctx_with(&[("role", serde_json::json!("admin"))]);
        let in_cond = Condition {
            left: "role".into(),
            op: Operator::In,
            right: Some(serde_json::json!(["admin", "ops", "dev"])),
        };
        assert!(evaluate_structured_condition(&in_cond, &ctx, None).unwrap());
        let not_in_cond = Condition {
            left: "role".into(),
            op: Operator::NotIn,
            right: Some(serde_json::json!(["guest", "viewer"])),
        };
        assert!(evaluate_structured_condition(&not_in_cond, &ctx, None).unwrap());
    }

    #[test]
    fn structured_left_resolves_result_path() {
        let ctx = ToolsExecutionContext::default();
        let result = serde_json::json!({
            "status": "ok",
            "data": {"count": 42}
        });
        let cond = Condition {
            left: "result.data.count".into(),
            op: Operator::Eq,
            right: Some(serde_json::json!(42)),
        };
        assert!(evaluate_structured_condition(&cond, &ctx, Some(&result)).unwrap());
    }

    #[test]
    fn structured_left_resolves_bare_result() {
        let ctx = ToolsExecutionContext::default();
        let result = serde_json::json!("hello");
        let cond = Condition {
            left: "result".into(),
            op: Operator::Eq,
            right: Some(serde_json::json!("hello")),
        };
        assert!(evaluate_structured_condition(&cond, &ctx, Some(&result)).unwrap());
    }

    #[test]
    fn structured_operator_serializes_snake_case() {
        let cond = Condition {
            left: "x".into(),
            op: Operator::NotIn,
            right: None,
        };
        let s = serde_json::to_string(&cond).unwrap();
        assert!(s.contains("\"not_in\""), "got: {s}");
        let parsed: Condition = serde_json::from_str(&s).unwrap();
        assert!(matches!(parsed.op, Operator::NotIn));
    }

    #[test]
    fn structured_in_returns_false_when_right_not_array() {
        let ctx = tools_ctx_with(&[("x", serde_json::json!(1))]);
        let cond = Condition {
            left: "x".into(),
            op: Operator::In,
            right: Some(serde_json::json!("not an array")),
        };
        assert!(!evaluate_structured_condition(&cond, &ctx, None).unwrap());
    }
}
