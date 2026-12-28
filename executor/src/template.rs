//! Template rendering for the local runtime: the server's own minijinja
//! renderer (noetl/cli#130).
//!
//! Every function here renders with
//! [`noetl_orchestrate_core::template::TemplateRenderer`], the environment
//! `noetl/server` builds commands with: minijinja with chainable undefined,
//! the core's 21 filters (`b64encode`, `b64decode`, `tojson`, `fromjson`,
//! `default`, `int`, `float`, `string`, `lower`, `upper`, `trim`, `split`,
//! `join`, `first`, `last`, `length`, `keys`, `values`, `items`, `get`,
//! `safe`) and 7 tests (`defined`, `undefined`, `none`, `string`, `number`,
//! `sequence`, `mapping`) over minijinja's built-in ones, and the whole
//! syntax: `{% if %}` / `{% for %}` / `{% set %}`, `{# … #}`, arithmetic,
//! comparisons, `in`, `~`.  One process-wide renderer is shared.
//!
//! # Context
//!
//! The CLI keeps its per-execution context as flat strings
//! (`HashMap<String, String>`: `workload.x`, `vars.a`, `fetch.data.id`,
//! `steps.fetch.status`, ...).  [`template_context`] turns it into the JSON
//! context minijinja reads, deterministically (keys sorted, parents before
//! children):
//!
//! - a dotted key is a path: `workload.nested.y` becomes
//!   `{"workload": {"nested": {"y": ...}}}`, merged with its siblings; a key
//!   whose parent holds a non-object value (a string, a list) is dropped, as
//!   on the server, where one key holds one value;
//! - a child whose text is what its parent's JSON already holds there keeps
//!   the parent's (typed) value;
//! - every other text is read by [`context_value`]: a JSON object / array
//!   text is that container, `true` / `false` a boolean, an integer or
//!   decimal written the way minijinja prints it a number, anything else
//!   (`"007"`, `"  pw  "`, `"1.50"`, `"True"`) the string as it is, so a
//!   value never renders as other text than it holds, booleans aside;
//! - the caller can name the JSON value a key holds ([`TypedLookup`]): the
//!   CLI runner passes its workload values (a YAML list or map, a string
//!   `"42"`, a boolean, null) and the scalars its step results bound;
//! - each step result is also `<step>.result`, except for a step named
//!   `steps` / `steps.<x>`: `steps` is the server's result namespace
//!   (noetl/cli#131), always there: `{}` until a step completes (unless a
//!   key `steps` is bound, a `set:` override), then the map of the bound
//!   `steps.<step>` envelopes;
//! - [`render_template_with_result`] binds its result JSON as `result`.
//!
//! Only the roots a template names are converted, so a render does not pay
//! for the whole context.
//!
//! # Migration note (noetl-executor 0.33.0)
//!
//! The hand-rolled renderer this replaces knew `{{ key }}` (exactly one space
//! each side) and `{{ key | lower / upper / trim / default }}`, and left any
//! other token as written.  The server's rules apply now:
//!
//! - an undefined name renders `""` (chainable undefined), so `{{ missing }}`
//!   or `{{ a.b.c }}` with nothing bound is empty instead of staying verbatim,
//!   and `{{ missing.a | default('x') }}` is `x`;
//! - spacing inside the braces does not matter (`{{x}}` renders);
//! - a malformed template (`{{ unclosed`, `{% if %}`) or an unknown filter /
//!   test is an error, not text (the core renderer itself returns text with
//!   an opener but no closer as is; the local runtime refuses it);
//! - a boolean renders `True` / `False`, a list or map renders as minijinja
//!   prints it (use `| tojson` for JSON text);
//! - [`render_template`] still trims its output, and [`render_value`] a
//!   leaf that stays a string, as the CLI always did;
//!   [`render_template_verbatim`] is the server's exact text;
//! - a filtered name no longer falls back to `workload.<name>`: the runner
//!   binds every workload key bare as well.
//!
//! Substitution stays single-pass: minijinja never re-reads a value it
//! substituted, so `{{ … }}` inside data stays data (noetl/ai-meta#477).

use anyhow::Result;
use noetl_orchestrate_core::template::TemplateRenderer;
use regex::Regex;
use rhai::Dynamic;
use serde_json::Value as J;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// The server's template environment, built once per process.
static RENDERER: LazyLock<TemplateRenderer> = LazyLock::new(TemplateRenderer::new);

/// The shared [`TemplateRenderer`] every function of this module renders
/// with (for callers that build their own JSON context).
pub fn renderer() -> &'static TemplateRenderer {
    &RENDERER
}

/// The JSON value the caller knows a bound key holds, when its text alone
/// would be read as something else (a YAML-text list, the string `"42"`, a
/// boolean, null): `(key, text) -> value`.  Consulted only for the text the
/// key holds right now, so a stale record is harmless when the lookup checks
/// it against `text`.
pub type TypedLookup<'a> = &'a dyn Fn(&str, &str) -> Option<J>;

/// A [`TypedLookup`] that knows nothing: every text goes through
/// [`context_value`].
fn untyped(_key: &str, _text: &str) -> Option<J> {
    None
}

/// Whether `s` holds template syntax the core renderer acts on (its own
/// check): a `{{ … }}` or a `{% … %}`.  A string without it renders as is.
pub fn contains_template_syntax(s: &str) -> bool {
    (s.contains("{{") && s.contains("}}")) || (s.contains("{%") && s.contains("%}"))
}

/// Refuse a template opener (`{{`, `{%`) that no closer (`}}`, `%}`) follows
/// anywhere: almost always a typo.  The core renderer would return such text
/// as is (it renders only text with a closed tag), which here would hide the
/// mistake, so the local runtime fails loudly instead.
fn refuse_unclosed(template: &str) -> Result<()> {
    if !contains_template_syntax(template) && (template.contains("{{") || template.contains("{%")) {
        anyhow::bail!(
            "Template error: Template parse error: unclosed template tag (a `{{{{` or `{{%` without `}}}}` / `%}}`)"
        );
    }
    Ok(())
}

/// [`refuse_unclosed`] for every string (keys included) of a structure.
fn refuse_unclosed_in(value: &J) -> Result<()> {
    match value {
        J::String(s) => refuse_unclosed(s),
        J::Array(items) => items.iter().try_for_each(refuse_unclosed_in),
        J::Object(map) => map.iter().try_for_each(|(k, v)| {
            refuse_unclosed(k)?;
            refuse_unclosed_in(v)
        }),
        _ => Ok(()),
    }
}

/// How the context reads a bound text nothing typed (see the module docs): a
/// JSON object / array text (no surrounding whitespace) is that container;
/// `true` / `false` a boolean; an integer written canonically (`42`, `-3`,
/// not `007`, `+1` or `-0`) or a decimal written as minijinja prints it
/// (`2.5`, `1.0`, not `1.50`, `.5` or `1e3`) a number; anything else the
/// string as is.  So a number renders as the text it came from.
pub fn context_value(text: &str) -> J {
    let container = (text.starts_with('{') && text.ends_with('}')) || (text.starts_with('[') && text.ends_with(']'));
    if container {
        if let Ok(v) = serde_json::from_str::<J>(text) {
            return v;
        }
    }
    match text {
        "true" => return J::Bool(true),
        "false" => return J::Bool(false),
        _ => {}
    }
    if let Ok(i) = text.parse::<i64>() {
        if i.to_string() == text {
            return J::Number(i.into());
        }
    }
    if text.contains('.') {
        if let Ok(f) = text.parse::<f64>() {
            if f.is_finite() && minijinja_float_text(f) == text {
                if let Some(n) = serde_json::Number::from_f64(f) {
                    return J::Number(n);
                }
            }
        }
    }
    J::String(text.to_string())
}

/// How minijinja prints a finite float: Rust's shortest form, with `.0`
/// added to an integral value.
fn minijinja_float_text(f: f64) -> String {
    let mut text = f.to_string();
    if !text.contains('.') {
        text.push_str(".0");
    }
    text
}

/// The text the CLI context holds for a JSON value (its runner's
/// `json_to_text`): a string as is, null blank, anything else JSON.
fn binding_text(value: &J) -> String {
    match value {
        J::String(s) => s.clone(),
        J::Null => String::new(),
        J::Bool(b) => b.to_string(),
        J::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// The root of a dotted key (`fetch` of `fetch.data.id`).
fn root_of(key: &str) -> &str {
    key.split_once('.').map_or(key, |(root, _)| root)
}

/// Whether a key belongs in a context limited to `names` (`None`: all).
fn wanted(names: Option<&HashSet<String>>, key: &str) -> bool {
    match names {
        Some(names) => names.contains(root_of(key)),
        None => true,
    }
}

/// Every identifier in `text`, read the way the core renderer's lexer reads
/// one ([`ident_len`]; a run that starts with a digit is a number, skipped
/// whole).  A superset of the root names a template can read: filter names,
/// keywords, attributes and literal words come along, which only means a few
/// more keys are converted.
fn referenced_names(text: &str, names: &mut HashSet<String>) {
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let len = ident_len(rest);
        if len > 0 {
            names.insert(rest[..len].to_string());
            i += len;
        } else {
            i += ident_run(rest).max(char_len(rest));
        }
    }
}

/// [`referenced_names`] of every string (keys included) in a structure.
fn value_names(value: &J, names: &mut HashSet<String>) {
    match value {
        J::String(s) => referenced_names(s, names),
        J::Array(items) => items.iter().for_each(|v| value_names(v, names)),
        J::Object(map) => {
            for (k, v) in map {
                referenced_names(k, names);
                value_names(v, names);
            }
        }
        _ => {}
    }
}

/// How [`build_context`] reads the bound texts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// Typed: the caller's [`TypedLookup`], the parent's JSON, then
    /// [`context_value`]; a non-object parent drops its dotted children.
    Typed,
    /// Every value is its text (a string); a key with dotted children is the
    /// object of those children ([`render_template_as_text`]), and a
    /// reference naming a bound key is still its text
    /// ([`bind_text_references`]).
    Text,
}

/// Bind `key` (a dotted path) to `text` in `root`: intermediate objects are
/// created or merged into; a non-object on the way drops the binding
/// ([`Reading::Typed`]) or is replaced by an object ([`Reading::Text`]); at
/// the leaf the caller's typed value wins, then a value the parent's JSON
/// already holds with this text, then [`context_value`] (typed), or the text
/// itself (text).
fn bind_path(root: &mut serde_json::Map<String, J>, key: &str, text: &str, typed: Option<J>, reading: Reading) {
    // A key with an empty segment (`a..b`, `a.`, `.`) names no path.
    if key.split('.').any(str::is_empty) {
        return;
    }
    let mut segments = key.split('.');
    let Some(mut last) = segments.next() else {
        return;
    };
    let mut map = root;
    for next in segments {
        let entry = map
            .entry(last.to_string())
            .or_insert_with(|| J::Object(serde_json::Map::new()));
        if !entry.is_object() && reading == Reading::Text {
            *entry = J::Object(serde_json::Map::new());
        }
        match entry {
            J::Object(child) => map = child,
            _ => return,
        }
        last = next;
    }
    if reading == Reading::Text {
        map.insert(last.to_string(), J::String(text.to_string()));
        return;
    }
    match (typed, map.get(last)) {
        (Some(value), _) => {
            map.insert(last.to_string(), value);
        }
        (None, Some(existing)) if binding_text(existing) == text => {}
        (None, _) => {
            map.insert(last.to_string(), context_value(text));
        }
    }
}

/// The context, limited to the roots in `names` (`None`: everything).
fn build_context(
    names: Option<&HashSet<String>>,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    result_json: Option<&J>,
    typed: TypedLookup,
    reading: Reading,
) -> HashMap<String, J> {
    let depth = |key: &str| key.matches('.').count();
    let mut entries: Vec<(&str, &str)> = variables
        .iter()
        .filter(|(k, _)| wanted(names, k))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    entries.sort_unstable_by(|a, b| depth(a.0).cmp(&depth(b.0)).then_with(|| a.0.cmp(b.0)));
    let mut root = serde_json::Map::new();
    for (key, text) in entries {
        bind_path(&mut root, key, text, typed(key, text), reading);
    }
    // `<step>.result`, never for a step named under `steps`: on the server
    // `steps` is the result namespace, which wins (noetl/cli#131).
    let mut results: Vec<(&str, &str)> = step_results
        .iter()
        .filter(|(name, _)| *name != "steps" && !name.starts_with("steps.") && wanted(names, name))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    results.sort_unstable();
    for (name, raw) in results {
        let key = format!("{name}.result");
        let value = typed(&key, raw);
        bind_path(&mut root, &key, raw, value, reading);
    }
    // The server's `steps` namespace is always there: `{}` before any step
    // completes, so `{{ steps | length }}` is 0 and `steps is mapping` holds
    // in the first step (codex r2 #1).  The CLI binds no bare `steps` key of
    // its own, only `steps.<step>` envelopes (whose parent this map then
    // is), so a bound `steps` is a `set:` / transition `args` override,
    // which wins.
    if wanted(names, "steps") && !root.contains_key("steps") {
        root.insert("steps".to_string(), J::Object(serde_json::Map::new()));
    }
    if let Some(result) = result_json {
        root.insert("result".to_string(), result.clone());
    }
    root.into_iter().collect()
}

/// The JSON context [`render_template`] and friends hand the core renderer
/// for these bindings (see the module docs), every root included.
pub fn template_context(
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    result_json: Option<&J>,
    typed: TypedLookup,
) -> HashMap<String, J> {
    build_context(None, variables, step_results, result_json, typed, Reading::Typed)
}

/// [`template_context`] limited to the roots `template` can name.
fn context_for(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    result_json: Option<&J>,
    typed: TypedLookup,
) -> HashMap<String, J> {
    let mut names = HashSet::new();
    referenced_names(template, &mut names);
    build_context(
        Some(&names),
        variables,
        step_results,
        result_json,
        typed,
        Reading::Typed,
    )
}

/// Render a template against the variable and step-result maps with the
/// server's renderer (`TemplateRenderer::render`): an undefined name renders
/// `""`; a malformed template (an unclosed tag included) or an unknown
/// filter / test is an error.  The output is trimmed, as the CLI always did
/// for these fields; [`render_template_verbatim`] is the server's exact text
/// (surrounding whitespace kept).
pub fn render_template(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
) -> Result<String> {
    render_template_typed(template, variables, step_results, None, &untyped)
}

/// [`render_template`] with `{{ result }}` bound to `result_json` (for
/// example the step's HTTP response body: `{{ result.body.name }}`,
/// `{{ result.items[0].id }}`).  `None` binds nothing.
pub fn render_template_with_result(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    result_json: Option<&J>,
) -> Result<String> {
    render_template_typed(template, variables, step_results, result_json, &untyped)
}

/// [`render_template_with_result`] with the caller's [`TypedLookup`].
pub fn render_template_typed(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    result_json: Option<&J>,
    typed: TypedLookup,
) -> Result<String> {
    let _profile = crate::profile::span(crate::profile::Phase::Render);
    Ok(render_raw(template, variables, step_results, result_json, typed)?
        .trim()
        .to_string())
}

/// The core renderer's exact output (`TemplateRenderer::render`, which
/// returns text without template syntax as is and drops one trailing line
/// break of the template), after [`refuse_unclosed`].
fn render_raw(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    result_json: Option<&J>,
    typed: TypedLookup,
) -> Result<String> {
    refuse_unclosed(template)?;
    if !contains_template_syntax(template) {
        return Ok(template.to_string());
    }
    let context = context_for(template, variables, step_results, result_json, typed);
    Ok(RENDERER.render(template, &context)?)
}

/// [`render_template`] for a value whose surrounding whitespace is data (a
/// password, a connection string): returned unchanged without template
/// syntax, otherwise rendered and a trailing line break of the template kept
/// (minijinja would drop it).
pub fn render_template_verbatim(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
) -> Result<String> {
    render_template_verbatim_typed(template, variables, step_results, &untyped)
}

/// [`render_template_verbatim`] with the caller's [`TypedLookup`].
pub fn render_template_verbatim_typed(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    typed: TypedLookup,
) -> Result<String> {
    let _profile = crate::profile::span(crate::profile::Phase::Render);
    refuse_unclosed(template)?;
    if !contains_template_syntax(template) {
        return Ok(template.to_string());
    }
    let mut rendered = render_raw(template, variables, step_results, None, typed)?;
    keep_trailing_break(template, &mut rendered);
    Ok(rendered)
}

/// Put back the trailing line break (`\n`, `\r\n` or `\r`) of `template`
/// that minijinja drops from its source, unless only whitespace separates it
/// from a tag closed with the `-` trim marker (`-}}`, `-%}`, `-#}`): that tag
/// strips the break on purpose, on the server too (codex r3 #3).
fn keep_trailing_break(template: &str, rendered: &mut String) {
    let (body, line_break) = if let Some(body) = template.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = template.strip_suffix('\n') {
        (body, "\n")
    } else if let Some(body) = template.strip_suffix('\r') {
        (body, "\r")
    } else {
        return;
    };
    if !ends_with_right_trim(body) {
        rendered.push_str(line_break);
    }
}

/// Whether `body`, ignoring trailing whitespace, ends with a tag closed by
/// minijinja's right-trim marker: a `-` right before `}}`, `%}` or `#}` (the
/// lexer takes no whitespace between them) that closes an actual `{{`, `{%`
/// or `{#` tag.  A literal `-}}` after a closed tag (`{{ v }} literal -}}`)
/// is text, and the break after it is kept (codex r4 #4).
fn ends_with_right_trim(body: &str) -> bool {
    let body = body.trim_end();
    ["-}}", "-%}", "-#}"].iter().any(|close| body.ends_with(close))
        && scan_tags(body).last().is_some_and(|tag| tag.end + 2 == body.len())
}

/// Render a template whose output is bound as text and must never be
/// retyped (a `kind: postgres` param): every bound value is its text.
///
/// - A template that is exactly one `{{ key }}` (a dotted name, any spacing
///   inside the braces) naming a bound key (or `<step>.result`) is that
///   key's text, byte for byte (a JSON text, `"007"`, `"false"`, `"  42  "`).
/// - Anything else is rendered by the core renderer over a context of
///   strings (a key with dotted children is the object of those children),
///   so `{{ name | upper }}`, `{{ a ~ '-' ~ b }}` or
///   `{% if x == 'y' %}...{% endif %}` work and `<{{ v }}>` is `<` + the
///   text + `>`.  Numbers are strings here: cast in the template
///   (`{{ n | int + 1 }}`) or in SQL.
/// - A reference that names a bound key is that key's exact text there too,
///   also when the key has dotted children (an object result `fetch.data`
///   with `fetch.data.id`): `prefix={{ fetch.data }}`,
///   `{{ fetch.data | string }}` and `{{ fetch.data ~ '!' }}` hold the bound
///   JSON text byte for byte, while `{{ fetch.data.id }}` still reads the
///   child ([`bind_text_references`], codex r2 #2).  So `| length` counts
///   its characters; `{{ fetch.data | fromjson | length }}` and
///   `{% for t in fetch.data | fromjson %}` read it as data.  A subscript
///   (`fetch.data['id']`) keeps the object of the children.
///
/// Surrounding whitespace and a trailing line break are kept, as in
/// [`render_template_verbatim`]; a malformed template is an error.
pub fn render_template_as_text(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
) -> Result<String> {
    let _profile = crate::profile::span(crate::profile::Phase::Render);
    refuse_unclosed(template)?;
    if !contains_template_syntax(template) {
        return Ok(template.to_string());
    }
    if let Some(text) = lone_bound_text(template, variables, step_results) {
        return Ok(text.to_string());
    }
    let mut names = HashSet::new();
    referenced_names(template, &mut names);
    let mut context = build_context(Some(&names), variables, step_results, None, &untyped, Reading::Text);
    let mut rendered = match bind_text_references(template, variables, step_results, &mut context) {
        Some(rewritten) => RENDERER.render(&rewritten, &context)?,
        None => RENDERER.render(template, &context)?,
    };
    keep_trailing_break(template, &mut rendered);
    Ok(rendered)
}

/// Words that are never a context name in a template (minijinja keywords,
/// literals and the names its statements define).
const TEMPLATE_KEYWORDS: &str = "and or not in is if else elif true false none True False None \
    loop self super caller varargs kwargs recursive";

/// Words of an `include` / `import` / `from` / `extends` tag that are part
/// of the statement, never a reference.
const INCLUDE_WORDS: &str = "ignore missing with without context";

/// Whether `word` is one of [`TEMPLATE_KEYWORDS`].
fn is_keyword(word: &str) -> bool {
    TEMPLATE_KEYWORDS.split_whitespace().any(|k| k == word)
}

/// Whether the core renderer's minijinja lexes Unicode identifiers (`café`,
/// `имя`).  Only its `unicode` feature does, which neither the server nor
/// this CLI enables today: there a non-ASCII letter in a tag is a syntax
/// error ("unexpected character"), on both sides, and a key such as `café`
/// is read with a subscript (`{{ workload['café'] }}`).  Probed once, so
/// the scanners below always split identifiers the way the renderer does.
static UNICODE_IDENTIFIERS: LazyLock<bool> =
    LazyLock::new(|| RENDERER.render("{{ é is defined }}", &HashMap::new()).is_ok());

/// Whether `c` can start an identifier (minijinja's lexer: `_`, an ASCII
/// letter, or with [`UNICODE_IDENTIFIERS`] any letter).
fn ident_start_char(c: char) -> bool {
    c == '_' || c.is_ascii_alphabetic() || (!c.is_ascii() && c.is_alphabetic() && *UNICODE_IDENTIFIERS)
}

/// Whether `c` belongs to an identifier (minijinja's lexer: `_`, an ASCII
/// letter or digit, or with [`UNICODE_IDENTIFIERS`] any letter or digit).
fn ident_char(c: char) -> bool {
    c == '_' || c.is_ascii_alphanumeric() || (!c.is_ascii() && c.is_alphanumeric() && *UNICODE_IDENTIFIERS)
}

/// The byte length of the identifier `text` starts with (0: none).
fn ident_len(text: &str) -> usize {
    match text.chars().next() {
        Some(c) if ident_start_char(c) => ident_run(text),
        _ => 0,
    }
}

/// The byte length of the run of [`ident_char`]s `text` starts with (a
/// number's digits and suffix included).
fn ident_run(text: &str) -> usize {
    text.find(|c: char| !ident_char(c)).unwrap_or(text.len())
}

/// The byte length of the attribute segment (after a `.`) `text` starts
/// with, as minijinja's parser takes one: an identifier, or an integer
/// index made of digits only (`0`, `12`).  0 when it is neither, so
/// `obj.1field` (an integer followed by a name: a syntax error) or `obj.`
/// ends the chain before the dot (codex r7 #1).
fn attribute_len(text: &str) -> usize {
    let name = ident_len(text);
    if name > 0 {
        return name;
    }
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || ident_run(text) != digits {
        return 0;
    }
    digits
}

/// The byte length of the first character of `text` (1 when empty, so a
/// scan always advances).
fn char_len(text: &str) -> usize {
    text.chars().next().map_or(1, char::len_utf8)
}

/// The identifier `text` ends with (`""` when it ends with anything else).
fn last_word(text: &str) -> &str {
    &text[text.trim_end_matches(ident_char).len()..]
}

/// Whether `c` is trimmed off a tag's text: whitespace and the whitespace
/// control markers `-` / `+`.
fn tag_trim(c: char) -> bool {
    c == '-' || c == '+' || c.is_whitespace()
}

/// The index just past the string literal opening at `start` (its quote,
/// backslash escapes skipped), at most `end`.
pub(crate) fn skip_string_literal(bytes: &[u8], start: usize, end: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < end {
        match bytes[i] {
            b'\\' => i += 2,
            b if b == quote => return i + 1,
            _ => i += 1,
        }
    }
    end
}

/// What a template tag is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TagKind {
    /// `{{ … }}`.
    Expression,
    /// `{% … %}`.
    Statement,
    /// `{# … #}`.
    Comment,
    /// The `{% raw %}` / `{% endraw %}` tags around a literal block.
    Raw,
}

/// A tag of a template: its kind and the text between its delimiters
/// (`start..end`, the trim markers included), so its closer (`}}`, `%}`,
/// `#}`) is at `end`.
#[derive(Clone, Copy, Debug)]
struct Tag {
    kind: TagKind,
    start: usize,
    end: usize,
}

/// Whether `text` (just past a `{%`) is the bare statement `name` the way
/// minijinja's lexer matches `raw` / `endraw` (its `skip_basic_tag`): an
/// optional `-` / `+`, ASCII whitespace, `name`, ASCII whitespace, an
/// optional `-` / `+`, then `%}`.  The offset just past that `%}`.
fn basic_tag(text: &str, name: &str) -> Option<usize> {
    let ascii_ws = |c: char| c.is_ascii_whitespace();
    let rest = text.strip_prefix(['-', '+']).unwrap_or(text);
    let rest = rest.trim_start_matches(ascii_ws).strip_prefix(name)?;
    let rest = rest.trim_start_matches(ascii_ws);
    let rest = rest.strip_prefix(['-', '+']).unwrap_or(rest);
    let rest = rest.strip_prefix("%}")?;
    Some(text.len() - rest.len())
}

/// The `{% endraw %}` tag closing a raw block whose text starts at `from`:
/// the first `{%` that opens an actual `endraw` tag ([`basic_tag`]), as
/// `(start, end)` offsets of the text between its delimiters.
fn find_endraw(template: &str, from: usize) -> Option<(usize, usize)> {
    let mut at = from;
    while let Some(k) = template[at..].find("{%") {
        let open = at + k + 2;
        if let Some(n) = basic_tag(&template[open..], "endraw") {
            return Some((open, open + n - 2));
        }
        at = open;
    }
    None
}

/// Every tag of a template, in order, the way minijinja's lexer sees them:
/// a closer inside a string literal of an expression or statement does not
/// close it, a comment ends at the first `#}`, the text of a `{% raw %}`
/// block is literal.  A tag without its closer ends the scan (the renderer
/// reports it).
fn scan_tags(template: &str) -> Vec<Tag> {
    let bytes = template.as_bytes();
    let mut tags = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] != b'{' {
            i += 1;
            continue;
        }
        let (kind, close) = match bytes[i + 1] {
            b'#' => {
                let start = i + 2;
                match template[start..].find("#}") {
                    Some(n) => {
                        tags.push(Tag {
                            kind: TagKind::Comment,
                            start,
                            end: start + n,
                        });
                        i = start + n + 2;
                    }
                    None => break,
                }
                continue;
            }
            b'{' => (TagKind::Expression, b'}'),
            b'%' => (TagKind::Statement, b'%'),
            _ => {
                i += 1;
                continue;
            }
        };
        let start = i + 2;
        let mut j = start;
        let mut end = None;
        while j < bytes.len() {
            match bytes[j] {
                b'"' | b'\'' => j = skip_string_literal(bytes, j, bytes.len()),
                b if b == close && bytes.get(j + 1) == Some(&b'}') => {
                    end = Some(j);
                    break;
                }
                _ => j += 1,
            }
        }
        let raw = match kind {
            TagKind::Statement => basic_tag(&template[start..], "raw"),
            _ => None,
        };
        if let Some(n) = raw {
            let end = start + n - 2;
            tags.push(Tag {
                kind: TagKind::Raw,
                start,
                end,
            });
            // Everything up to the actual `{% endraw %}` tag is literal text,
            // the word `endraw` and other tags included (codex r6 #3).
            let Some((open, close_at)) = find_endraw(template, end + 2) else {
                break;
            };
            tags.push(Tag {
                kind: TagKind::Raw,
                start: open,
                end: close_at,
            });
            i = close_at + 2;
            continue;
        }
        let Some(end) = end else { break };
        i = end + 2;
        tags.push(Tag { kind, start, end });
    }
    tags
}

/// The identifiers of a tag's text (string literals and numbers skipped):
/// `(start, end, depth)`, offsets into `text` and the bracket nesting.
fn tag_words(text: &str) -> Vec<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            i = skip_string_literal(bytes, i, bytes.len());
            continue;
        }
        let len = ident_len(&text[i..]);
        if len > 0 {
            out.push((i, i + len, depth));
            i += len;
            continue;
        }
        if b.is_ascii_digit() {
            i += ident_run(&text[i..]);
            continue;
        }
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += char_len(&text[i..]);
    }
    out
}

/// The byte ranges of `text` between its top-level (outside brackets and
/// string literals) `sep` bytes.
fn split_top(text: &str, sep: u8) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut from = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_string_literal(bytes, i, bytes.len());
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b if b == sep && depth == 0 => {
                parts.push((from, i));
                from = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push((from, bytes.len()));
    parts
}

/// The offset of `text`'s top-level assignment `=` (not `==`, `!=`, `<=`,
/// `>=`), if any.
fn assignment_at(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_string_literal(bytes, i, bytes.len());
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b'=' if depth == 0 => {
                let doubled = bytes.get(i + 1) == Some(&b'=');
                let compound = i > 0 && matches!(bytes[i - 1], b'=' | b'!' | b'<' | b'>');
                if !doubled && !compound {
                    return Some(i);
                }
                if doubled {
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The offset just past the bracket group opening at `open` in `text`.
fn group_end(text: &str, open: usize) -> usize {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_string_literal(bytes, i, bytes.len());
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// The names a parameter list (`a, b=1`, the text inside a macro's or a
/// call block's parentheses) declares.
fn parameter_names(params: &str) -> Vec<&str> {
    split_top(params, b',')
        .into_iter()
        .filter_map(|(from, to)| {
            let part = &params[from..to];
            let name = part[..assignment_at(part).unwrap_or(part.len())].trim();
            let ident = !name.is_empty() && ident_len(name) == name.len();
            ident.then_some(name)
        })
        .collect()
}

/// The parameter group of a `{% macro name(…) %}` or `{% call(…) … %}` tag
/// text: the offsets of its `(` and of the end of the group.
fn parameter_group(text: &str, head_end: usize, macro_decl: bool) -> Option<(usize, usize)> {
    let open = if macro_decl {
        head_end + text[head_end..].find('(')?
    } else {
        let rest = &text[head_end..];
        let skipped = rest.len() - rest.trim_start().len();
        rest.trim_start().starts_with('(').then_some(head_end + skipped)?
    };
    Some((open, group_end(text, open)))
}

/// The text of a [`tag_words`] word.
fn word_of<'t>(text: &'t str, word: &(usize, usize, usize)) -> &'t str {
    &text[word.0..word.1]
}

/// The first top-level word `name` after a tag's head word.
fn top_word(text: &str, words: &[(usize, usize, usize)], name: &str) -> Option<(usize, usize, usize)> {
    let found = words.iter().skip(1).find(|w| w.2 == 0 && word_of(text, w) == name);
    found.copied()
}

/// A statement tag's head keyword (`for`, `endfor`, `set`, …), with the
/// offset (into its text) where the head ends.
fn statement_head<'t>(text: &'t str, words: &[(usize, usize, usize)]) -> Option<(&'t str, usize)> {
    words.first().map(|&(start, end, _)| (&text[start..end], end))
}

/// The parts of a statement tag (absolute byte ranges of the template) that
/// hold expressions, whose names may be references, each with the
/// parameter names of a `{% macro %}` / `{% call(…) %}` signature that are
/// locals there: never the head keyword, nor the names it declares (a `for`
/// target, a `set` target, macro and call block parameters), nor the names
/// a `filter`, `block`, `import` / `from` statement uses as names (codex r4
/// #2).  A signature's default values (`{% macro m(x=fetch.data) %}`) are
/// expressions (codex r7 #2); minijinja evaluates them in the macro's own
/// frame, so a name rooted at one of its parameters there is no reference.
/// A call block's callable (`wrapper(cmd.id)` in `{% call(cmd)
/// wrapper(cmd.id) %}`) is evaluated in the enclosing frame, where its
/// parameters are not bound (codex r11 #2).
fn statement_operands<'t>(template: &'t str, tag: &Tag) -> Vec<(usize, usize, Vec<&'t str>)> {
    let text: &'t str = &template[tag.start..tag.end];
    let words = tag_words(text);
    let Some((head, head_end)) = statement_head(text, &words) else {
        return Vec::new();
    };
    let top = |name: &str| top_word(text, &words, name);
    let at = |offset: usize| tag.start + offset;
    let span = |from: usize, to: usize| vec![(from, to, Vec::new())];
    let whole = |from: usize| span(from, tag.end);
    match head {
        // The iterable, and apart from it a loop filter (`if …`), where the
        // loop target is in scope ([`template_locals`]; codex r10 #1).
        "for" => {
            let Some(inw) = top("in") else { return Vec::new() };
            let filter = words
                .iter()
                .find(|w| w.0 > inw.0 && w.2 == 0 && word_of(text, w) == "if");
            match filter {
                Some(f) => vec![(at(inw.1), at(f.0), Vec::new()), (at(f.1), tag.end, Vec::new())],
                None => whole(at(inw.1)),
            }
        }
        "set" => assignment_at(text).map_or_else(Vec::new, |eq| whole(at(eq + 1))),
        // A `with` block's values, never the names it assigns (codex r10 #1).
        "with" => {
            let rest = &text[head_end..];
            split_top(rest, b',')
                .into_iter()
                .filter_map(|(from, to)| {
                    let eq = assignment_at(&rest[from..to])?;
                    Some((at(head_end + from + eq + 1), at(head_end + to), vec![]))
                })
                .collect()
        }
        "if" | "elif" | "do" | "autoescape" | "include" | "extends" => whole(at(head_end)),
        "import" => span(at(head_end), top("as").map_or(tag.end, |w| at(w.0))),
        "from" => span(at(head_end), top("import").map_or(tag.end, |w| at(w.0))),
        "filter" => words.get(1).map_or_else(Vec::new, |w| whole(at(w.1))),
        "macro" | "call" => {
            let macro_decl = head == "macro";
            let Some((open, end)) = parameter_group(text, head_end, macro_decl) else {
                return if macro_decl { Vec::new() } else { whole(at(head_end)) };
            };
            let inner = open + 1;
            let params = &text[inner..end.saturating_sub(1).max(inner)];
            let names = parameter_names(params);
            let mut ranges: Vec<(usize, usize, Vec<&'t str>)> = split_top(params, b',')
                .into_iter()
                .filter_map(|(from, to)| {
                    let eq = assignment_at(&params[from..to])?;
                    Some((at(inner + from + eq + 1), at(inner + to), names.clone()))
                })
                .collect();
            if !macro_decl {
                ranges.push((at(end), tag.end, Vec::new()));
            }
            ranges
        }
        _ => Vec::new(),
    }
}

/// The expression texts of a template, in order, as the renderer evaluates
/// them: the body of every `{{ … }}` tag and every expression operand of a
/// `{% … %}` statement ([`statement_operands`]: an `if` / `elif` condition,
/// a `for` iterable, a `set` value, ...), without the whitespace control
/// markers (`{{-`, `-}}`, `-%}`).  Comments and the text of a `{% raw %}`
/// block are skipped, as the renderer skips them.  For static checks of the
/// names a template reads (`noetl dsl validate`'s dialect scanners).
pub fn expression_texts(template: &str) -> Vec<&str> {
    let tags = scan_tags(template);
    expression_spans(template, &tags)
        .into_iter()
        .map(|(text, _, _)| text)
        .collect()
}

/// [`expression_texts`], each with the names that are template locals where
/// it is evaluated (codex r10 #1): the names a statement defines that are
/// in scope there ([`template_locals`]: a `for` target and `loop` in the
/// loop body and filter, a `set`, `with`, `import` / `from` name, a macro's
/// name and parameters, a call block's parameters), plus, in a macro's or
/// call block's default values, its parameters.  A reference rooted at one
/// of them reads that local, never the context.  Only names that are locals
/// there on every path count (codex r11 #4): not a name that only some
/// `{% if %}` branches assign.
pub fn scoped_expression_texts(template: &str) -> Vec<(&str, Vec<&str>)> {
    let tags = scan_tags(template);
    let locals = template_locals(template, &tags);
    expression_spans(template, &tags)
        .into_iter()
        .map(|(text, at, params)| {
            let mut names = locals.names_at(at);
            for name in params {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            (text, names)
        })
        .collect()
}

/// The [`expression_texts`] of `tags`, each with its byte offset in the
/// template and the parameter names of its tag's signature
/// ([`statement_operands`]).
fn expression_spans<'t>(template: &'t str, tags: &[Tag]) -> Vec<(&'t str, usize, Vec<&'t str>)> {
    let mut out = Vec::new();
    for tag in tags {
        match tag.kind {
            TagKind::Expression => {
                let text = &template[tag.start..tag.end];
                let stripped = text.strip_prefix(['-', '+']).unwrap_or(text);
                let at = tag.start + (text.len() - stripped.len());
                let text = stripped.strip_suffix(['-', '+']).unwrap_or(stripped);
                out.push((text, at, Vec::new()));
            }
            TagKind::Statement => {
                for (from, to, params) in statement_operands(template, tag) {
                    let mut text = &template[from..to];
                    if to == tag.end {
                        text = text.strip_suffix(['-', '+']).unwrap_or(text);
                    }
                    out.push((text, from, params));
                }
            }
            TagKind::Comment | TagKind::Raw => {}
        }
    }
    out
}

/// Where the names a template's statements define shadow the context:
/// `(name, from, to, sure)` byte ranges of the template (codex r4 #3).  A
/// name a statement defines is local only inside its scope, so outside it a
/// reference with the same name is the context's.  `sure` is false where
/// the name is a local only on some paths (codex r11 #4: after an `{% if %}`
/// whose other branch does not assign it, the context's value shows through
/// when that branch runs).
struct Locals<'t>(Vec<(&'t str, usize, usize, bool)>);

impl<'t> Locals<'t> {
    /// Whether `name` may be a local at byte `at` (on some path to it).
    fn shadows(&self, name: &str, at: usize) -> bool {
        self.0
            .iter()
            .any(|&(n, from, to, _)| n == name && from <= at && at < to)
    }

    /// Whether `name` is a local at byte `at` on every path to it.
    fn surely_shadows(&self, name: &str, at: usize) -> bool {
        self.names_at(at).contains(&name)
    }

    /// The names that are locals at byte `at` on every path to it, each once.
    fn names_at(&self, at: usize) -> Vec<&'t str> {
        let mut names = Vec::new();
        for &(n, from, to, sure) in &self.0 {
            if sure && from <= at && at < to && !names.contains(&n) {
                names.push(n);
            }
        }
        names
    }
}

/// The names an assignment target (`cmd`, `a, b`, `(cmd, (x, y))`) declares:
/// every identifier of a destructuring target (codex r11 #3), never a
/// dotted `{% set ns.attr = … %}` one, which sets an attribute.
fn target_names(lhs: &str) -> Vec<&str> {
    tag_words(lhs)
        .iter()
        .filter(|w| !lhs[..w.0].ends_with('.') && !lhs[w.1..].starts_with('.'))
        .map(|w| word_of(lhs, w))
        .collect()
}

/// The scopes of the names a template's statements define, following
/// minijinja's frames: a `{% for %}` target (destructuring included) from
/// its `if` filter (else from the end of the tag) to the loop's
/// `{% else %}` or `{% endfor %}`; minijinja's `loop` in the loop body; a
/// `{% with %}` assignment, a `{% macro %}` or `{% call(…) %}` block's
/// parameters (and a macro's own name) inside the block; a `{% set %}`,
/// `{% import %}` or `{% from %}` name from the end of its tag (a block
/// `{% set %}` from its `{% endset %}`, a macro's name from its
/// `{% endmacro %}`) to the end of the enclosing `for` / `with` / `macro` /
/// `call` / `block` body, or of the template (`if`, `filter` and
/// `autoescape` bodies are no scope of their own).  An assignment in an
/// `{% if %}` branch is a local to the end of that branch, and after the
/// `{% endif %}` only where every branch (an `{% else %}` included)
/// assigns it; otherwise, there, a local on some paths only (codex r11 #4).
fn template_locals<'t>(template: &'t str, tags: &[Tag]) -> Locals<'t> {
    type Ranges<'a> = Vec<(&'a str, usize, usize, bool)>;
    struct Frame<'a> {
        head: &'a str,
        scope: bool,
        /// Locals on every path from their offset, and on some paths only.
        names: Vec<(&'a str, usize)>,
        maybe: Vec<(&'a str, usize)>,
        assigns: Vec<&'a str>,
        /// An `if`: the names each of its finished branches assigns (`None`
        /// before the first ends), the names any of them may assign, and
        /// whether it has an `else`.
        every: Option<Vec<&'a str>>,
        some: Vec<&'a str>,
        otherwise: bool,
    }
    fn frame<'a>(head: &'a str, scope: bool, names: Vec<(&'a str, usize)>) -> Frame<'a> {
        Frame {
            head,
            scope,
            names,
            maybe: Vec::new(),
            assigns: Vec::new(),
            every: None,
            some: Vec::new(),
            otherwise: false,
        }
    }
    // Into the enclosing scope, or the `if` branch that assigns them.
    fn declare<'a>(stack: &mut [Frame<'a>], names: impl IntoIterator<Item = &'a str>, from: usize, sure: bool) {
        if let Some(target) = stack.iter_mut().rev().find(|f| f.scope || f.head == "if") {
            let list = if sure { &mut target.names } else { &mut target.maybe };
            list.extend(names.into_iter().map(|n| (n, from)));
        }
    }
    // A frame's (or an `if` branch's) locals end at `to`.
    fn close<'a>(frame: &mut Frame<'a>, to: usize, ranges: &mut Ranges<'a>) {
        ranges.extend(frame.names.drain(..).map(|(n, from)| (n, from, to, true)));
        ranges.extend(frame.maybe.drain(..).map(|(n, from)| (n, from, to, false)));
    }
    fn end_branch<'a>(frame: &mut Frame<'a>, to: usize, ranges: &mut Ranges<'a>) {
        let sure: Vec<&'a str> = frame.names.iter().map(|&(n, _)| n).collect();
        frame.some.extend(sure.iter().copied());
        frame.some.extend(frame.maybe.iter().map(|&(n, _)| n));
        frame.every = Some(match frame.every.take() {
            Some(every) => every.into_iter().filter(|n| sure.contains(n)).collect(),
            None => sure,
        });
        close(frame, to, ranges);
    }
    let mut ranges = Vec::new();
    let mut stack = vec![frame("", true, Vec::new())];
    for tag in tags.iter().filter(|t| t.kind == TagKind::Statement) {
        let text: &'t str = &template[tag.start..tag.end];
        let words = tag_words(text);
        let Some((head, head_end)) = statement_head(text, &words) else {
            continue;
        };
        let after = tag.end + 2;
        let opened = tag.start - 2;
        match head {
            "for" => {
                let n = words
                    .iter()
                    .skip(1)
                    .position(|w| w.2 == 0 && word_of(text, w) == "in")
                    .map_or(words.len(), |p| p + 1);
                let from = words[n..]
                    .iter()
                    .find(|w| w.2 == 0 && word_of(text, w) == "if")
                    .map_or(after, |w| tag.start + w.0);
                let mut names: Vec<_> = words[1..n].iter().map(|w| (word_of(text, w), from)).collect();
                // minijinja's loop variable, in the body only (a loop filter
                // is an inner loop without one).
                names.push(("loop", after));
                stack.push(frame(head, true, names));
            }
            "with" => {
                let rest: &'t str = &text[head_end..];
                let names = split_top(rest, b',')
                    .into_iter()
                    .flat_map(|(from, to)| {
                        let part = &rest[from..to];
                        match assignment_at(part) {
                            Some(eq) => target_names(&part[..eq]),
                            None => Vec::new(),
                        }
                    })
                    .map(|n| (n, after))
                    .collect();
                stack.push(frame(head, true, names));
            }
            "macro" | "call" => {
                let names = parameter_group(text, head_end, head == "macro")
                    .map(|(open, end)| parameter_names(&text[open + 1..end.saturating_sub(1).max(open + 1)]))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|n| (n, after))
                    .collect();
                let mut block = frame(head, true, names);
                // A macro's name: stored in the enclosing scope at its
                // `{% endmacro %}`, and, through the macro's closure, its own
                // name inside its body (codex r10 #3).
                if let Some(name) = words.get(1).filter(|_| head == "macro").map(|w| word_of(text, w)) {
                    block.names.push((name, after));
                    block.assigns.push(name);
                }
                stack.push(block);
            }
            "block" => stack.push(frame(head, true, Vec::new())),
            "if" | "filter" | "autoescape" => stack.push(frame(head, false, Vec::new())),
            "set" => {
                let lhs: &'t str = &text[head_end..assignment_at(text).unwrap_or(text.len())];
                let targets = target_names(lhs);
                if assignment_at(text).is_some() {
                    declare(&mut stack, targets, after, true);
                } else {
                    // A block `{% set x %}…{% endset %}` assigns at its end.
                    let mut block = frame(head, false, Vec::new());
                    block.assigns = targets.into_iter().take(1).collect();
                    stack.push(block);
                }
            }
            "else" | "elif" => {
                if let Some(top) = stack.last_mut() {
                    if top.head == "if" {
                        end_branch(top, opened, &mut ranges);
                        top.otherwise = head == "else";
                    } else if top.head == "for" && head == "else" {
                        close(top, opened, &mut ranges);
                    }
                }
            }
            "import" => {
                let alias = words
                    .iter()
                    .skip_while(|w| word_of(text, w) != "as")
                    .nth(1)
                    .map(|w| word_of(text, w));
                declare(&mut stack, alias, after, true);
            }
            "from" => {
                let imported: Vec<&'t str> = words
                    .iter()
                    .skip_while(|w| word_of(text, w) != "import")
                    .skip(1)
                    .map(|w| word_of(text, w))
                    .collect();
                let mut names = Vec::new();
                for (k, name) in imported.iter().enumerate() {
                    let aliased = imported.get(k + 1) == Some(&"as");
                    if *name != "as" && !aliased && !INCLUDE_WORDS.split_whitespace().any(|w| w == *name) {
                        names.push(*name);
                    }
                }
                declare(&mut stack, names, after, true);
            }
            _ if head.starts_with("end") && stack.len() > 1 => {
                if let Some(mut closed) = stack.pop() {
                    if closed.head == "if" {
                        end_branch(&mut closed, opened, &mut ranges);
                        let every = match closed.every.take() {
                            Some(every) if closed.otherwise => every,
                            _ => Vec::new(),
                        };
                        let mut maybe = std::mem::take(&mut closed.some);
                        maybe.retain(|n| !every.contains(n));
                        declare(&mut stack, every, after, true);
                        declare(&mut stack, maybe, after, false);
                    }
                    close(&mut closed, opened, &mut ranges);
                    declare(&mut stack, closed.assigns, after, true);
                }
            }
            _ => {}
        }
    }
    for mut open in stack {
        close(&mut open, template.len(), &mut ranges);
    }
    Locals(ranges)
}

/// Text mode's exact text for whole references (codex r2 #2): the context
/// [`Reading::Text`] builds turns a bound key with dotted children (an
/// object result `fetch.data`, its fields `fetch.data.id`) into the object
/// of those children, and a JSON context cannot hold a value that renders
/// as the key's own text yet answers `.id`.  So every reference in the
/// template that names a bound key exactly (a dotted name, `<step>.result`
/// included, or a bare name whose context value is not its text) is
/// replaced by a private name bound to that key's text: `{{ fetch.data }}`,
/// `{{ fetch.data | string }}` and `{{ fetch.data ~ '!' }}` hold the exact
/// bound text, and a child reference, being bound itself, its own text (an
/// array's `fetch.data.0` included).
///
/// The template is only scanned, never re-parsed: inside `{{ }}` and the
/// expression part of `{% %}` ([`statement_operands`]: never a statement's
/// keyword or the names it declares) a name chain (`a.b.0.c`) outside
/// string literals is a reference unless it follows a `.` (an attribute of
/// another expression), a `|` (a filter name) or `is` / `is not` (a test),
/// is followed by `(` (a call), `[` (a subscript, which reads the object)
/// or a lone `=` (a keyword argument, an assignment), is a keyword, or is
/// rooted at a name a statement defines, where that name is in scope on
/// every path ([`template_locals`]).  Those keep the object, as before.
/// Rooted at a name that is a local on some paths only (assigned in an
/// `{% if %}` branch, codex r13), the reference becomes a run-time choice,
/// `(<text> if root == <copy of root's context value> else chain)`: the
/// bound text when no assignment ran, the local otherwise.  A
/// `{% for %}` over a bound key iterates its text: `{% for t in v | fromjson %}`
/// reads it as data.  `None` when nothing needs replacing.
fn bind_text_references(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    context: &mut HashMap<String, J>,
) -> Option<String> {
    let tags = scan_tags(template);
    let locals = template_locals(template, &tags);
    let bytes = template.as_bytes();
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    let mut private: HashMap<&str, String> = HashMap::new();
    let mut copies: HashMap<&str, String> = HashMap::new();
    let mut generated = 0usize;
    // A prefix the template never spells, so no generated name can be one of
    // its identifiers (bound or not, codex r3 #2).
    let mut prefix = String::from("__noetl_text_");
    while template.contains(&prefix) {
        prefix.push('_');
    }
    for tag in &tags {
        let (start, end) = (tag.start, tag.end);
        let (ranges, include) = match tag.kind {
            TagKind::Expression => (vec![(start, end, Vec::new())], false),
            TagKind::Statement => {
                let head = template[start..end].trim_start_matches(tag_trim);
                let include = ["include", "import", "from", "extends"]
                    .iter()
                    .any(|h| head.starts_with(h) && !head[h.len()..].starts_with(ident_char));
                (statement_operands(template, tag), include)
            }
            TagKind::Comment | TagKind::Raw => continue,
        };
        let mut i = start;
        while i < end {
            let b = bytes[i];
            if b == b'"' || b == b'\'' {
                i = skip_string_literal(bytes, i, end);
                continue;
            }
            if b.is_ascii_digit() {
                while i < end {
                    let run = ident_run(&template[i..end]);
                    if run > 0 {
                        i += run;
                    } else if bytes[i] == b'.' {
                        i += 1;
                    } else {
                        break;
                    }
                }
                continue;
            }
            let len = ident_len(&template[i..end]);
            if len == 0 {
                i += char_len(&template[i..end]);
                continue;
            }
            let chain_start = i;
            i += len;
            while i + 1 < end && bytes[i] == b'.' {
                let run = attribute_len(&template[i + 1..end]);
                if run == 0 {
                    break;
                }
                i += 1 + run;
            }
            let chain = &template[chain_start..i];
            let Some((_, _, params)) = ranges.iter().find(|r| (r.0..r.1).contains(&chain_start)) else {
                continue;
            };
            if bytes[chain_start - 1] == b'.' || params.contains(&root_of(chain)) {
                continue;
            }
            if include && INCLUDE_WORDS.split_whitespace().any(|k| k == chain) {
                continue;
            }
            let before = template[start..chain_start].trim_end();
            let previous = last_word(before);
            let not_is = previous == "not" && last_word(before[..before.len() - 3].trim_end()) == "is";
            let test = previous == "is" || not_is;
            let after = template[i..end].trim_start();
            let kwarg = after.starts_with('=') && !after.starts_with("==");
            let operand =
                !before.ends_with('|') && !test && !after.starts_with('(') && !after.starts_with('[') && !kwarg;
            let root = root_of(chain);
            if !operand || is_keyword(chain) || locals.surely_shadows(root, chain_start) {
                continue;
            }
            let Some(text) = resolve_plain(variables, step_results, chain) else {
                continue;
            };
            let exact = matches!(context.get(chain), Some(J::String(s)) if s == text);
            if !chain.contains('.') && exact {
                continue;
            }
            // A local on some paths only (an `{% if %}` branch assigned it,
            // codex r13): which one the reference reads is known at run time
            // only, so the rewrite asks then.  The root still equal to (a
            // copy of) its context value means no assignment ran.
            let root_value = match context.get(root) {
                Some(value) if locals.shadows(root, chain_start) => Some(value.clone()),
                None if locals.shadows(root, chain_start) => continue,
                _ => None,
            };
            let mut fresh = |context: &mut HashMap<String, J>, value: J| {
                let mut name = format!("{prefix}{generated}");
                generated += 1;
                while context.contains_key(&name) {
                    name.push('_');
                }
                context.insert(name.clone(), value);
                name
            };
            let name = match private.get(chain) {
                Some(name) => name.clone(),
                None => {
                    let name = fresh(context, J::String(text.to_string()));
                    private.insert(chain, name.clone());
                    name
                }
            };
            let replacement = match root_value {
                None => name,
                Some(value) => {
                    let copy = match copies.get(root) {
                        Some(copy) => copy.clone(),
                        None => {
                            let copy = fresh(context, value);
                            copies.insert(root, copy.clone());
                            copy
                        }
                    };
                    format!("({name} if {root} == {copy} else {chain})")
                }
            };
            replacements.push((chain_start, i, replacement));
        }
    }
    if replacements.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(template.len());
    let mut copied = 0;
    for (start, end, name) in replacements {
        out.push_str(&template[copied..start]);
        out.push_str(&name);
        copied = end;
    }
    out.push_str(&template[copied..]);
    Some(out)
}

/// The bound text of a template that is exactly one `{{ dotted.name }}`
/// (see [`render_template_as_text`]).  Only a chain minijinja parses as a
/// plain lookup takes this shortcut (codex r7 #1): its root an identifier
/// that is no keyword or literal (`{{ true }}` is the boolean, `{{ none }}`
/// none, even with a workload key of that name), each attribute an
/// identifier or an integer index ([`attribute_len`]), and no two indexes
/// in a row (`a.0.1` lexes a float).  Anything else (`{{ obj.1field }}`, a
/// syntax error) is left to the renderer.
fn lone_bound_text<'a>(
    template: &str,
    variables: &'a HashMap<String, String>,
    step_results: &'a HashMap<String, String>,
) -> Option<&'a str> {
    let inner = template.strip_prefix("{{")?.strip_suffix("}}")?.trim();
    if !is_plain_lookup(inner) {
        return None;
    }
    resolve_plain(variables, step_results, inner)
}

/// Whether minijinja parses `expr` as a plain lookup (see
/// [`lone_bound_text`] for the exact rule).
fn is_plain_lookup(expr: &str) -> bool {
    let root = ident_len(expr);
    if root == 0 || is_keyword(&expr[..root]) {
        return false;
    }
    let mut i = root;
    let mut index = false;
    while i < expr.len() {
        let Some(rest) = expr[i..].strip_prefix('.') else {
            return false;
        };
        let len = attribute_len(rest);
        let digits = len > 0 && rest.as_bytes()[0].is_ascii_digit();
        if len == 0 || (digits && index) {
            return false;
        }
        index = digits;
        i += 1 + len;
    }
    true
}

/// The JSON value the server's core renderer
/// (`noetl_orchestrate_core::template::TemplateRenderer::render_to_value`)
/// makes of a rendered string: a JSON object / array text parses as JSON;
/// `true` / `True` / `false` / `False` is a boolean; an integer or finite
/// float is a number; `null`, `None` or blank is null; anything else stays
/// the (untrimmed) string.  Like the core, this applies to every string, a
/// literal one included.
pub fn typed_value(rendered: &str) -> J {
    let trimmed = rendered.trim();
    if (trimmed.starts_with('{') && trimmed.ends_with('}')) || (trimmed.starts_with('[') && trimmed.ends_with(']')) {
        if let Ok(v) = serde_json::from_str(rendered) {
            return v;
        }
    }
    match trimmed {
        "true" | "True" => return J::Bool(true),
        "false" | "False" => return J::Bool(false),
        _ => {}
    }
    if let Ok(i) = trimmed.parse::<i64>() {
        return J::Number(i.into());
    }
    if let Ok(f) = trimmed.parse::<f64>() {
        if let Some(n) = serde_json::Number::from_f64(f) {
            return J::Number(n);
        }
    }
    if trimmed == "null" || trimmed == "None" || trimmed.is_empty() {
        return J::Null;
    }
    J::String(rendered.to_string())
}

/// Render one template string to a JSON value with the core's
/// `TemplateRenderer::render_to_value`: rendered, then typed like
/// [`typed_value`], and a lone `{{ expr }}` naming a container whose plain
/// render is not JSON (a `null` field) is rendered again through `| tojson`.
pub fn render_to_value_typed(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    result_json: Option<&J>,
    typed: TypedLookup,
) -> Result<J> {
    let _profile = crate::profile::span(crate::profile::Phase::Render);
    refuse_unclosed(template)?;
    let context = context_for(template, variables, step_results, result_json, typed);
    Ok(RENDERER.render_to_value(template, &context)?)
}

/// Render a tool-config structure the way the server builds a command (core
/// `TemplateRenderer::render_value`): every string leaf is rendered once and
/// typed (`render_to_value`, which re-renders a lone `{{ obj }}` through
/// `| tojson` when its plain render is not JSON), object KEYS are rendered
/// too (as text), containers recurse, and non-string scalars are kept.  A
/// leaf that stays a string, and a key, is trimmed, as [`render_template`]
/// trims (`"{{ cmd.stdout }}"` has no trailing newline); use
/// [`render_value_verbatim_typed`] where whitespace is data.
pub fn render_value(
    value: &J,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
) -> Result<J> {
    render_value_typed(value, variables, step_results, None, &untyped)
}

/// [`render_value`] with `{{ result }}` bound to `result_json` and the
/// caller's [`TypedLookup`].
pub fn render_value_typed(
    value: &J,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    result_json: Option<&J>,
    typed: TypedLookup,
) -> Result<J> {
    let _profile = crate::profile::span(crate::profile::Phase::Render);
    refuse_unclosed_in(value)?;
    let mut names = HashSet::new();
    value_names(value, &mut names);
    let context = build_context(
        Some(&names),
        variables,
        step_results,
        result_json,
        typed,
        Reading::Typed,
    );
    render_value_in(value, &context)
}

/// The core's `TemplateRenderer::render_value` walk (string leaves through
/// `render_to_value`, keys through `render`, containers recursing), with a
/// leaf that stays a string, and every key, trimmed as [`render_template`]
/// trims.
fn render_value_in(value: &J, context: &HashMap<String, J>) -> Result<J> {
    Ok(match value {
        J::String(s) => match RENDERER.render_to_value(s, context)? {
            J::String(text) => J::String(text.trim().to_string()),
            other => other,
        },
        J::Array(items) => J::Array(
            items
                .iter()
                .map(|v| render_value_in(v, context))
                .collect::<Result<_>>()?,
        ),
        J::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(
                    RENDERER.render(k, context)?.trim().to_string(),
                    render_value_in(v, context)?,
                );
            }
            J::Object(out)
        }
        other => other.clone(),
    })
}

/// [`render_value_typed`] where surrounding whitespace is data (http `json:`,
/// shell `env:`): every string leaf goes through the core's
/// `render_to_value` (so a lone `{{ obj }}` naming a container whose plain
/// render is not JSON, a `null` field, is re-rendered through `| tojson`
/// and stays that object), but a leaf that stays a string is not trimmed
/// and keeps the template's trailing line break, as
/// [`render_template_verbatim`] keeps it.  Keys render as text, verbatim
/// too; a string without template syntax is typed like [`typed_value`].
pub fn render_value_verbatim_typed(
    value: &J,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    typed: TypedLookup,
) -> Result<J> {
    let _profile = crate::profile::span(crate::profile::Phase::Render);
    refuse_unclosed_in(value)?;
    let mut names = HashSet::new();
    value_names(value, &mut names);
    let context = build_context(Some(&names), variables, step_results, None, typed, Reading::Typed);
    render_value_verbatim_in(value, &context)
}

/// The [`render_value_verbatim_typed`] walk.
fn render_value_verbatim_in(value: &J, context: &HashMap<String, J>) -> Result<J> {
    Ok(match value {
        J::String(s) if !contains_template_syntax(s) => typed_value(s),
        J::String(s) => match RENDERER.render_to_value(s, context)? {
            J::String(mut text) => {
                keep_trailing_break(s, &mut text);
                J::String(text)
            }
            other => other,
        },
        J::Array(items) => J::Array(
            items
                .iter()
                .map(|v| render_value_verbatim_in(v, context))
                .collect::<Result<_>>()?,
        ),
        J::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let mut key = RENDERER.render(k, context)?;
                if contains_template_syntax(k) {
                    keep_trailing_break(k, &mut key);
                }
                out.insert(key, render_value_verbatim_in(v, context)?);
            }
            J::Object(out)
        }
        other => other.clone(),
    })
}

/// Render every string of `value` as text that is never read as another
/// type (`kind: object_store`): `"007"`, `"true"` and `"{\"a\": 1}"` stay
/// strings, and surrounding whitespace and a trailing line break are kept
/// ([`render_template_verbatim`]).
///
/// The one exception is a string that is exactly one `{{ expr }}` whose value
/// is a map or a list: it becomes that map or list.  The value's own type
/// decides, never its text, so a string holding JSON text stays a string, as
/// does `{{ expr | tojson }}`.  Map keys are not templates.
pub fn render_text_tree_typed(
    value: &J,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    typed: TypedLookup,
) -> Result<J> {
    let _profile = crate::profile::span(crate::profile::Phase::Render);
    Ok(match value {
        J::String(s) => match lone_container(s, variables, step_results, typed) {
            Some(container) => container,
            None => J::String(render_template_verbatim_typed(s, variables, step_results, typed)?),
        },
        J::Array(items) => J::Array(
            items
                .iter()
                .map(|v| render_text_tree_typed(v, variables, step_results, typed))
                .collect::<Result<_>>()?,
        ),
        J::Object(map) => J::Object(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), render_text_tree_typed(v, variables, step_results, typed)?)))
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

/// The map or list a template that is exactly one `{{ expr }}` evaluates to.
/// `None` for any other value or template, and for one that does not render
/// (the caller's text render reports the error).
fn lone_container(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    typed: TypedLookup,
) -> Option<J> {
    let expr = lone_expression(template)?;
    let context = context_for(template, variables, step_results, None, typed);
    if is_plain_lookup(expr) {
        // Straight from the context: the core's `tojson` writes a float as a
        // string.
        let mut segments = expr.split('.');
        let mut value = context.get(segments.next()?)?;
        for segment in segments {
            value = match value {
                J::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
                other => other.get(segment)?,
            };
        }
        return (value.is_object() || value.is_array()).then(|| value.clone());
    }
    let is_container = format!(
        "{{% set noetl_lone_value = {expr} %}}{{% if noetl_lone_value is mapping or noetl_lone_value is sequence \
         %}}1{{% endif %}}"
    );
    if RENDERER.render(&is_container, &context).ok()? != "1" {
        return None;
    }
    // A container prints as JSON unless it holds a null, a boolean or an odd
    // character; only then is [`JSON_MACRO`] needed.
    let printed = RENDERER.render(template, &context).ok()?;
    serde_json::from_str(&printed).ok().or_else(|| {
        let json = RENDERER
            .render(
                &format!("{JSON_MACRO}{{% set noetl_lone_value = {expr} %}}{{{{ noetl_json(noetl_lone_value) }}}}"),
                &context,
            )
            .ok()?;
        serde_json::from_str(&json).ok()
    })
}

/// `noetl_json(v)`: `v` as JSON text with every type kept.  The core's
/// `tojson` writes a float as a string (`"2.5"`), and the core renderer
/// returns only text, never the expression's value, so the types are read
/// inside the template.  An undefined value is null (that is how the context
/// holds a JSON null), and so is a float JSON cannot hold.
const JSON_MACRO: &str = "\
{%- macro noetl_json(v) -%}
  {%- if v is undefined or v is none -%} null
  {%- elif v is string -%} {{ v | tojson }}
  {%- elif v is boolean -%} {% if v %}true{% else %}false{% endif %}
  {%- elif v is number -%} {% if v | string in ['NaN', 'inf', '-inf'] %}null{% else %}{{ v }}{% endif %}
  {%- elif v is mapping -%}
    {{ '{' }}
    {%- for k in v -%}
      {% if not loop.first %},{% endif %}{{ k | string | tojson }}:{{ noetl_json(v[k]) }}
    {%- endfor -%}
    {{ '}' }}
  {%- elif v is iterable -%}
    [{% for item in v %}{% if not loop.first %},{% endif %}{{ noetl_json(item) }}{% endfor %}]
  {%- else -%} {{ v | string | tojson }}
  {%- endif -%}
{%- endmacro -%}";

/// The expression of a template that is one `{{ expr }}` and nothing else,
/// not even whitespace around it (the rule noetl-tools'
/// `TemplateEngine::render_text_with` applies).  Brackets must balance
/// outside string literals, so `{{ a }}{{ b }}` is not one.
fn lone_expression(template: &str) -> Option<&str> {
    let inner = template.strip_prefix("{{")?.strip_suffix("}}")?;
    let inner = inner.strip_prefix(['-', '+']).unwrap_or(inner);
    let inner = inner.strip_suffix(['-', '+']).unwrap_or(inner);
    let bytes = inner.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_string_literal(bytes, i, bytes.len());
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.checked_sub(1)?,
            _ => {}
        }
        i += 1;
    }
    let expr = inner.trim();
    (depth == 0 && !expr.is_empty()).then_some(expr)
}

/// A structure rendered with the caller's string renderer (for example
/// [`render_template_verbatim`], which keeps surrounding whitespace): string
/// leaves are rendered and typed by [`typed_value`], object keys are
/// rendered as text, containers recurse.  [`render_value`] is the server's
/// exact path; use this one only where the strings must render differently.
/// It sees only text, so a lone `{{ obj }}` whose plain render is not JSON
/// (a `null` field) stays a string: [`render_value_verbatim_typed`] keeps
/// such an object.
pub fn render_value_with(value: &J, render: &dyn Fn(&str) -> Result<String>) -> Result<J> {
    Ok(match value {
        J::String(s) => typed_value(&render(s)?),
        J::Array(items) => J::Array(
            items
                .iter()
                .map(|v| render_value_with(v, render))
                .collect::<Result<_>>()?,
        ),
        J::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(render(k)?, render_value_with(v, render)?);
            }
            J::Object(out)
        }
        other => other.clone(),
    })
}

/// Filter token: `{{ var | filter }}`.
const FILTER_PATTERN: &str = r"\{\{\s*(?P<fvar>[a-zA-Z_][a-zA-Z0-9_.]*)\s*\|\s*(?P<fname>[a-zA-Z_]+)\s*\}\}";
/// Plain token: exactly `{{ key }}` (one space each side).
const PLAIN_PATTERN: &str = r"\{\{ (?P<key>[^{}]*?) \}\}";

/// The tokens [`render_template_tokens_with`] knows: filter or plain tokens.
/// Compiled once per process.
static TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("{FILTER_PATTERN}|{PLAIN_PATTERN}")).expect("template token pattern compiles")
});

/// Substitute the `{{ ... }}` tokens a guard reads as values, passing each
/// substituted value through `wrap` (for example to quote it as data), for
/// the local guard evaluator (`condition::evaluate_guard`).
///
/// A plain `{{ key }}` (one space each side) whose key is bound (a variable,
/// or `<step>.result`) is its text, exactly; a `{{ var | filter }}` token is
/// rendered by the core renderer (any of its filters; a filter it refuses
/// falls back to the historical `lower` / `upper` / `trim` / as-is reading).
/// Every other token (an expression, an unbound name) stays as written for
/// the guard evaluator.  Returns the rendered text (not trimmed) and the
/// number of tokens substituted; `Err` carries the token whose value `wrap`
/// refused.
pub fn render_template_tokens_with(
    template: &str,
    variables: &HashMap<String, String>,
    step_results: &HashMap<String, String>,
    wrap: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<(String, usize), String> {
    let _profile = crate::profile::span(crate::profile::Phase::Render);
    let mut count = 0usize;
    let mut refused: Option<String> = None;
    let mut context: Option<HashMap<String, J>> = None;
    let rendered = TOKEN_RE.replace_all(template, |caps: &regex::Captures| {
        let value = if let (Some(var), Some(filter)) = (caps.name("fvar"), caps.name("fname")) {
            let context = context.get_or_insert_with(|| context_for(template, variables, step_results, None, &untyped));
            Some(
                RENDERER
                    .render(&caps[0], context)
                    .unwrap_or_else(|_| resolve_filter(variables, var.as_str(), filter.as_str())),
            )
        } else {
            resolve_plain(variables, step_results, &caps["key"]).map(str::to_string)
        };
        let Some(value) = value else {
            return caps[0].to_string();
        };
        count += 1;
        wrap(&value).unwrap_or_else(|| {
            refused.get_or_insert_with(|| caps[0].to_string());
            String::new()
        })
    });
    match refused {
        Some(token) => Err(token),
        None => Ok((rendered.into_owned(), count)),
    }
}

/// The historical reading of a `{{ var | filter }}` token the core renderer
/// refused (an unknown filter, `first` of an empty list): the variable's text
/// (empty when unbound), lowered / uppered / trimmed for those filters.
fn resolve_filter(variables: &HashMap<String, String>, var_name: &str, filter_name: &str) -> String {
    let value = variables.get(var_name).map(String::as_str).unwrap_or("");
    match filter_name {
        "lower" => value.to_lowercase(),
        "upper" => value.to_uppercase(),
        "trim" => value.trim().to_string(),
        _ => value.to_string(),
    }
}

/// Resolve a plain `{{ key }}` token: `<step>.result` from the step results,
/// then a direct key lookup.  `None` leaves the token untouched.
///
/// `steps.result` / `steps.<x>.result` is never a step named `steps` /
/// `steps.<x>`: on the server `steps` is the result namespace, which wins
/// over a step so named (noetl/cli#131), so the key is looked up as is.
fn resolve_plain<'a>(
    variables: &'a HashMap<String, String>,
    step_results: &'a HashMap<String, String>,
    key: &str,
) -> Option<&'a str> {
    if let Some(step_name) = key
        .strip_suffix(".result")
        .filter(|name| *name != "steps" && !name.starts_with("steps."))
    {
        if let Some(value) = step_results.get(step_name) {
            return Some(value);
        }
    }
    variables.get(key).map(|s| s.as_str())
}

/// Get a value from JSON using a path like `"status"`, `"body.name"`,
/// or `"items[0].id"`.
pub fn get_json_path(json: &J, path: &str) -> J {
    let parts: Vec<&str> = path.split('.').collect();
    let mut current = json.clone();

    for part in parts {
        // Handle array index notation like items[0].
        if part.contains('[') {
            if let Some(bracket_pos) = part.find('[') {
                let key = &part[..bracket_pos];
                let idx_str = &part[bracket_pos + 1..part.len() - 1];

                if !key.is_empty() {
                    current = current.get(key).cloned().unwrap_or(J::Null);
                }

                if let Ok(idx) = idx_str.parse::<usize>() {
                    current = current.get(idx).cloned().unwrap_or(J::Null);
                }
            }
        } else {
            current = current.get(part).cloned().unwrap_or(J::Null);
        }
    }

    current
}

/// Convert a `serde_json::Value` into a `rhai::Dynamic` for scripting.
pub fn json_to_rhai(value: &J) -> Dynamic {
    use rhai::{Array, Map};

    match value {
        J::Null => Dynamic::UNIT,
        J::Bool(b) => Dynamic::from(*b),
        J::Number(n) => {
            if let Some(i) = n.as_i64() {
                Dynamic::from(i)
            } else if let Some(f) = n.as_f64() {
                Dynamic::from(f)
            } else {
                Dynamic::from(n.to_string())
            }
        }
        J::String(s) => Dynamic::from(s.clone()),
        J::Array(arr) => {
            let mut rhai_array = Array::new();
            for item in arr {
                rhai_array.push(json_to_rhai(item));
            }
            Dynamic::from(rhai_array)
        }
        J::Object(obj) => {
            let mut rhai_map = Map::new();
            for (k, v) in obj {
                rhai_map.insert(k.to_string().into(), json_to_rhai(v));
            }
            Dynamic::from(rhai_map)
        }
    }
}

/// Stringify a `rhai::Dynamic` value into a JSON-shaped string for
/// embedding into rendered output.
pub fn rhai_to_json_string(value: &Dynamic) -> String {
    if value.is_unit() {
        "null".to_string()
    } else if let Some(b) = value.clone().try_cast::<bool>() {
        b.to_string()
    } else if let Some(i) = value.clone().try_cast::<i64>() {
        i.to_string()
    } else if let Some(f) = value.clone().try_cast::<f64>() {
        f.to_string()
    } else if let Some(s) = value.clone().try_cast::<String>() {
        // Quote string values.
        format!("\"{}\"", s)
    } else if let Some(arr) = value.clone().try_cast::<rhai::Array>() {
        let items: Vec<String> = arr.iter().map(rhai_to_json_string).collect();
        format!("[{}]", items.join(","))
    } else if let Some(map) = value.clone().try_cast::<rhai::Map>() {
        let pairs: Vec<String> = map
            .iter()
            .map(|(k, v)| format!("\"{}\":{}", k, rhai_to_json_string(v)))
            .collect();
        format!("{{{}}}", pairs.join(","))
    } else {
        // Fallback to debug representation.
        format!("{:?}", value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn render(template: &str, variables: &HashMap<String, String>) -> String {
        render_template(template, variables, &HashMap::new()).unwrap()
    }

    /// A context in the shapes the runner binds: workload keys bare and
    /// under `workload.`, a step result's fields and its raw text.
    fn sample() -> (HashMap<String, String>, HashMap<String, String>) {
        let v = vars(&[
            ("name", "Alice"),
            ("workload.name", "Alice"),
            ("count", "41"),
            ("workload.count", "41"),
            ("ratio", "2.5"),
            ("flag", "true"),
            ("off", "false"),
            ("zip", "007"),
            ("pw", "  inner pw  "),
            ("items", r#"["apple","banana","cherry"]"#),
            ("user", r#"{"email":"a@example.com","id":123,"tags":["x","y"]}"#),
            ("user.email", "a@example.com"),
            ("user.id", "123"),
            ("empty", ""),
            ("nested.a.b", "deep"),
            ("fetch.data", r#"{"id":"42","ok":false,"rows":[{"n":1},{"n":2}]}"#),
            ("fetch.data.id", "42"),
            ("fetch.data.ok", "false"),
            ("encoded", "QWxpY2U="),
            ("json_text", r#"{"k":[1,2]}"#),
            ("csv", "a,b,c"),
        ]);
        let mut s = HashMap::new();
        s.insert("fetch".to_string(), r#"{"data":{"id":"42"}}"#.to_string());
        (v, s)
    }

    fn r(template: &str) -> String {
        let (v, s) = sample();
        render_template(template, &v, &s).unwrap_or_else(|e| panic!("{template}: {e}"))
    }

    #[test]
    fn render_template_substitutes_workload_var() {
        let variables = vars(&[("workload.cluster", "noetl")]);
        assert_eq!(
            render(
                "kind load docker-image noetl:latest --name {{ workload.cluster }}",
                &variables
            ),
            "kind load docker-image noetl:latest --name noetl"
        );
    }

    #[test]
    fn render_template_applies_lower_filter() {
        let variables = vars(&[("workload.NAME", "NOETL")]);
        assert_eq!(render("{{ workload.NAME | lower }}", &variables), "noetl");
    }

    #[test]
    fn render_template_with_result_navigates_json() {
        let none = HashMap::new();
        let json = json!({"body": {"name": "noetl"}, "items": [{"id": 42}, {"id": 99}]});
        let out = render_template_with_result(
            "name = {{ result.body.name }} {{ result.items[1].id }} {{ result.items.0.id }}",
            &none,
            &none,
            Some(&json),
        )
        .unwrap();
        assert_eq!(out, "name = noetl 99 42");
        // Without a result, `result` is undefined.
        assert_eq!(render("[{{ result.body.name }}]", &none), "[]");
    }

    #[test]
    fn verbatim_render_keeps_surrounding_whitespace() {
        let v = vars(&[("workload.pw", "  inner pw  ")]);
        let none = HashMap::new();
        let verbatim = |t: &str| render_template_verbatim(t, &v, &none).unwrap();
        // No template syntax: returned unchanged, spaces included.
        assert_eq!(verbatim("  lit pw  "), "  lit pw  ");
        assert_eq!(verbatim("\tx\n"), "\tx\n");
        // With a token: rendered, neither the value nor the text trimmed.
        assert_eq!(verbatim(" {{ workload.pw }} "), "   inner pw   ");
        assert_eq!(verbatim("{{ workload.pw }}"), "  inner pw  ");
        // The trailing line break minijinja drops is kept.
        assert_eq!(verbatim("{{ workload.pw }}\n"), "  inner pw  \n");
        assert_eq!(verbatim("{{ workload.pw }}\r\n"), "  inner pw  \r\n");
        // The trimming renderer, for contrast.
        assert_eq!(render(" {{ workload.pw }} ", &v), "inner pw");
        assert_eq!(render("  literal  ", &v), "literal");
        // An unknown name renders empty (chainable undefined).
        assert_eq!(verbatim(" {{ nope }} "), "  ");
    }

    #[test]
    fn context_value_keeps_text_that_is_not_canonical() {
        for (text, want) in [
            ("42", json!(42)),
            ("-3", json!(-3)),
            ("2.5", json!(2.5)),
            ("1.0", json!(1.0)),
            ("true", json!(true)),
            ("false", json!(false)),
            (r#"{"a":[1]}"#, json!({"a": [1]})),
            ("[1,\"x\"]", json!([1, "x"])),
            ("007", json!("007")),
            ("+1", json!("+1")),
            ("-0", json!("-0")),
            ("1.50", json!("1.50")),
            (".5", json!(".5")),
            ("1e3", json!("1e3")),
            ("inf", json!("inf")),
            ("NaN", json!("NaN")),
            ("  42  ", json!("  42  ")),
            ("  inner pw  ", json!("  inner pw  ")),
            ("True", json!("True")),
            ("null", json!("null")),
            ("", json!("")),
            (" [1] ", json!(" [1] ")),
            ("{not json}", json!("{not json}")),
            ("99999999999999999999", json!("99999999999999999999")),
        ] {
            assert_eq!(context_value(text), want, "{text:?}");
        }
    }

    /// A value renders as the text it came from (booleans aside).
    #[test]
    fn scalars_render_as_their_text() {
        let (v, s) = sample();
        for (key, want) in [
            ("count", "41"),
            ("ratio", "2.5"),
            ("zip", "007"),
            ("pw", "  inner pw  "),
            ("empty", ""),
        ] {
            let template = format!("{{{{ {key} }}}}");
            assert_eq!(render_template_verbatim(&template, &v, &s).unwrap(), want, "{key}");
        }
        assert_eq!(r("{{ flag }} {{ off }}"), "True False");
    }

    #[test]
    fn context_materializes_dotted_keys_deterministically() {
        let (v, s) = sample();
        let first = template_context(&v, &s, None, &untyped);
        for _ in 0..20 {
            assert_eq!(template_context(&v, &s, None, &untyped), first);
        }
        assert_eq!(first["nested"], json!({"a": {"b": "deep"}}));
        assert_eq!(first["workload"], json!({"name": "Alice", "count": 41}));
        // The parent's JSON keeps its types; the children agree with it.
        assert_eq!(first["fetch"]["data"]["id"], json!("42"));
        assert_eq!(first["fetch"]["data"]["ok"], json!(false));
        assert_eq!(first["fetch"]["result"], json!({"data": {"id": "42"}}));
        assert_eq!(first["user"]["tags"], json!(["x", "y"]));
    }

    #[test]
    fn dotted_keys_merge_into_their_parent() {
        let v = vars(&[("a", r#"{"x":1}"#), ("a.y", "2"), ("a.x", "1"), ("a.z.w", "deep")]);
        assert_eq!(
            template_context(&v, &HashMap::new(), None, &untyped)["a"],
            json!({"x": 1, "y": 2, "z": {"w": "deep"}})
        );
        // A child with other text replaces the parent's field.
        let v = vars(&[("a", r#"{"x":1}"#), ("a.x", "changed")]);
        assert_eq!(render("{{ a.x }}", &v), "changed");
    }

    /// A key under a parent that holds a string (or a list) is dropped, as on
    /// the server, where one key holds one value; nothing panics.
    #[test]
    fn a_scalar_parent_wins_over_its_dotted_children() {
        let v = vars(&[
            ("event", "other"),
            ("event.kind", "x"),
            ("rows", "[1,2]"),
            ("rows.0", "9"),
        ]);
        assert_eq!(render("{{ event }}|{{ event.kind }}|{{ rows.0 }}", &v), "other||1");
        let v = vars(&[("a..b", "x"), (".", "y"), ("a.", "z")]);
        assert_eq!(render("[{{ a }}]", &v), "[]");
    }

    #[test]
    fn a_typed_lookup_names_the_value() {
        let v = vars(&[("s", "42"), ("b", "true"), ("list", "- a\n- b"), ("gone", "null")]);
        let typed = |key: &str, text: &str| -> Option<J> {
            match (key, text) {
                ("s", "42") => Some(json!("42")),
                ("b", "true") => Some(json!("true")),
                ("list", "- a\n- b") => Some(json!(["a", "b"])),
                ("gone", "null") => Some(J::Null),
                _ => None,
            }
        };
        let none = HashMap::new();
        let out = render_template_typed(
            "{{ s is string }} {{ b }} {{ list | length }} {{ list | join('+') }} {{ gone | default('d') }}",
            &v,
            &none,
            None,
            &typed,
        )
        .unwrap();
        assert_eq!(out, "True true 2 a+b d");
        // Without the lookup the texts are read on their own.
        assert_eq!(
            render("{{ s is number }} {{ b }} {{ list | length }} {{ gone }}", &v),
            "True True 7 null"
        );
    }

    #[test]
    fn all_core_filters() {
        for (template, want) in [
            ("{{ name | b64encode }}", "QWxpY2U="),
            ("{{ encoded | b64decode }}", "Alice"),
            ("{{ json_text | tojson }}", r#"{"k":[1,2]}"#),
            ("{{ ('[1, 2]' | fromjson) | length }}", "2"),
            ("{{ missing | default('fb') }}", "fb"),
            ("{{ name | default('fb') }}", "Alice"),
            ("{{ '7.9' | int }}", "7"),
            ("{{ count | float }}", "41.0"),
            ("{{ count | string }}", "41"),
            ("{{ name | lower }}", "alice"),
            ("{{ name | upper }}", "ALICE"),
            ("{{ pw | trim }}", "inner pw"),
            ("{{ csv | split(',') | join('|') }}", "a|b|c"),
            ("{{ items | join(', ') }}", "apple, banana, cherry"),
            ("{{ items | first }}", "apple"),
            ("{{ items | last }}", "cherry"),
            ("{{ items | length }} {{ name | length }} {{ user | length }}", "3 5 3"),
            ("{{ user | keys | sort | join(',') }}", "email,id,tags"),
            ("{{ (user | values | length) }}", "3"),
            (
                "{% for k, v in user | items | sort %}{{ k }};{% endfor %}",
                "email;id;tags;",
            ),
            ("{{ user | get('email') }}", "a@example.com"),
            ("{{ name | safe }}", "Alice"),
        ] {
            assert_eq!(r(template), want, "{template}");
        }
    }

    #[test]
    fn all_core_tests() {
        for (template, want) in [
            ("{{ name is defined }} {{ missing is defined }}", "True False"),
            ("{{ missing is undefined }} {{ name is undefined }}", "True False"),
            ("{{ none is none }} {{ name is none }}", "True False"),
            (
                "{{ name is string }} {{ count is string }} {{ zip is string }}",
                "True False True",
            ),
            (
                "{{ count is number }} {{ ratio is number }} {{ zip is number }}",
                "True True False",
            ),
            ("{{ items is sequence }} {{ user is sequence }}", "True False"),
            ("{{ user is mapping }} {{ items is mapping }}", "True False"),
            ("{{ flag is boolean }} {{ 'true' is boolean }}", "True False"),
            ("{% if missing is defined %}y{% else %}n{% endif %}", "n"),
        ] {
            assert_eq!(r(template), want, "{template}");
        }
    }

    #[test]
    fn control_structures_comments_and_expressions() {
        for (template, want) in [
            ("{% if flag %}on{% else %}off{% endif %}", "on"),
            ("{% if off %}on{% else %}off{% endif %}", "off"),
            (
                "{% for i in items %}{{ loop.index }}={{ i }} {% endfor %}",
                "1=apple 2=banana 3=cherry",
            ),
            ("{% for row in fetch.data.rows %}{{ row.n }}{% endfor %}", "12"),
            ("{% set total = count + 1 %}{{ total }}", "42"),
            ("a{# a comment #}b{{ name }}", "abAlice"),
            // Without `{{ }}` / `{% %}` the core returns the text as is.
            ("a{# a comment #}b", "a{# a comment #}b"),
            (
                "{{ count + 1 }} {{ count * 2 }} {{ 7 // 2 }} {{ 7 % 4 }} {{ 2 ** 3 }}",
                "42 82 3 3 8",
            ),
            ("{{ ratio * 2 }}", "5.0"),
            ("{{ name ~ '-' ~ count }}", "Alice-41"),
            ("{{ name | replace('A', 'a') }}", "alice"),
            (
                "{{ count > 40 }} {{ count == 41 }} {{ name != 'Bob' }}",
                "True True True",
            ),
            ("{{ count < 40 or ratio >= 2.5 }}", "True"),
            ("{{ 'banana' in items }} {{ 'kiwi' not in items }}", "True True"),
            ("{{ 'lic' in name }} {{ 'email' in user }}", "True True"),
            (
                "{{ user.email }} {{ user['id'] }} {{ user.tags[1] }}",
                "a@example.com 123 y",
            ),
            ("{{ fetch.result.data.id }}", "42"),
            ("{{ name if flag else 'no' }}", "Alice"),
        ] {
            assert_eq!(r(template), want, "{template}");
        }
    }

    #[test]
    fn chainable_undefined() {
        assert_eq!(r("[{{ missing }}]"), "[]");
        assert_eq!(r("[{{ missing.a.b }}]"), "[]");
        assert_eq!(r("{{ missing.a.b | default('x') }}"), "x");
        assert_eq!(r("[{{ nested.a.nope }}]"), "[]");
        assert_eq!(r("{{x}}|{{name}}"), "|Alice", "spacing does not matter");
    }

    #[test]
    fn malformed_templates_fail_loudly() {
        let (v, s) = sample();
        for template in [
            "{{ unclosed",
            "{% if %}x{% endif %}",
            "{% if flag %}no end",
            "{{ name | nonexistent_filter }}",
            "{{ name is nonexistent_test }}",
            "{% for %}{% endfor %}",
        ] {
            assert!(render_template(template, &v, &s).is_err(), "{template}");
            assert!(render_template_verbatim(template, &v, &s).is_err(), "{template}");
            assert!(render_value(&json!({"k": template}), &v, &s).is_err(), "{template}");
        }
    }

    /// The core passes an opener without a closer through as text; the
    /// local runtime refuses it, a closed literal `{{ '{{' }}` renders.
    #[test]
    fn an_unclosed_opener_is_refused() {
        let none = HashMap::new();
        assert_eq!(
            renderer().render("{{ unclosed", &HashMap::new()).unwrap(),
            "{{ unclosed"
        );
        for template in ["{{ unclosed", "a {% if", "x {{ y }"] {
            assert!(render_template(template, &none, &none).is_err(), "{template}");
        }
        assert_eq!(render_template("{{ '{{' }}x", &none, &none).unwrap(), "{{x");
        assert_eq!(render_template("a } b %} c", &none, &none).unwrap(), "a } b %} c");
    }

    #[test]
    fn render_template_does_not_reexpand_substituted_values() {
        // A substituted value must never be scanned for further `{{ }}`
        // tokens; otherwise untrusted data could pull in other variables.
        let variables = vars(&[
            ("workload.a", "{{ workload.secret }}"),
            ("workload.secret", "S"),
            ("b", "{{ vars.c }}"),
            ("vars.c", "C"),
            ("stmt", "{% if true %}S{% endif %}"),
        ]);
        let mut step_results = HashMap::new();
        step_results.insert("fetch".to_string(), "{{ workload.secret }}".to_string());
        for _ in 0..50 {
            let result = render_template(
                "x {{ workload.a }} {{ b }} {{ fetch.result }} {{ workload.a | upper }}",
                &variables,
                &step_results,
            )
            .unwrap();
            assert_eq!(
                result,
                "x {{ workload.secret }} {{ vars.c }} {{ workload.secret }} {{ WORKLOAD.SECRET }}"
            );
            assert_eq!(
                render_template("[{{ stmt }}]", &variables, &step_results).unwrap(),
                "[{% if true %}S{% endif %}]"
            );
        }
    }

    #[test]
    fn render_template_with_result_does_not_reexpand_json_values() {
        let variables = vars(&[("workload.secret", "S"), ("workload.name", "n")]);
        let json = json!({"body": "{{ workload.secret }}"});
        for _ in 0..50 {
            let result = render_template_with_result(
                "{{ result.body }} {{ workload.name }}",
                &variables,
                &HashMap::new(),
                Some(&json),
            )
            .unwrap();
            assert_eq!(result, "{{ workload.secret }} n");
        }
    }

    /// noetl/cli#131: a step named `steps` does not answer `steps.result`;
    /// the variable of that name (the namespace's `steps.result`, a step
    /// named `result`) does.
    #[test]
    fn steps_result_is_the_namespace_not_a_step_named_steps() {
        let mut step_results = HashMap::new();
        step_results.insert("steps".to_string(), "named".to_string());
        step_results.insert("steps.x".to_string(), "named-x".to_string());
        step_results.insert("fetch".to_string(), "fetched".to_string());
        let variables = vars(&[("steps.result", "envelope")]);
        let render = |t: &str| render_template(t, &variables, &step_results).unwrap();
        assert_eq!(render("{{ steps.result }}"), "envelope");
        assert_eq!(render("[{{ steps.x.result }}]"), "[]");
        assert_eq!(render("{{ fetch.result }}"), "fetched");
        let empty = HashMap::new();
        assert_eq!(
            render_template("[{{ steps.result }}]", &empty, &step_results).unwrap(),
            "[]"
        );
    }

    /// noetl/cli#131: a filtered `steps.<x>` name never reads a workload key
    /// `steps.<x>` (or `steps`): before step `a` has an envelope it renders
    /// empty, and once it has one it renders the envelope's field.  No name
    /// falls back to `workload.<name>` any more (the runner binds workload
    /// keys bare too).
    #[test]
    fn filtered_steps_token_has_no_workload_fallback() {
        let step_results = HashMap::new();
        let before = vars(&[
            ("workload.steps.a.status", " workload "),
            ("workload.steps", " ws "),
            ("workload.other", " o "),
        ]);
        let render = |t: &str, v: &HashMap<String, String>| render_template(t, v, &step_results).unwrap();
        assert_eq!(render("[{{ steps.a.status | trim }}]", &before), "[]");
        // The namespace itself is there, empty (codex r2 #1).
        assert_eq!(render("[{{ steps | trim }}]", &before), "[{}]");
        assert_eq!(render("[{{ other | trim }}]", &before), "[]");
        assert_eq!(render("[{{ workload.other | trim }}]", &before), "[o]");
        let after = vars(&[
            ("workload.steps.a.status", " workload "),
            ("steps.a.status", " COMPLETED "),
        ]);
        assert_eq!(render("[{{ steps.a.status | trim }}]", &after), "[COMPLETED]");
    }

    /// Codex r2 #1: the server's `steps` namespace exists before any step
    /// completes, empty, in every reading (typed, value, text); after a step
    /// completes a bare `steps` is the map of the bound envelopes; a bound
    /// `steps` (a `set:` override) wins.
    #[test]
    fn the_steps_namespace_is_an_empty_map_before_any_step() {
        let none = HashMap::new();
        let first = "{{ steps | length }}|{{ steps is mapping }}|{{ steps | tojson }}";
        assert_eq!(render(first, &none), "0|True|{}");
        assert_eq!(render_template_as_text(first, &none, &none).unwrap(), "0|True|{}");
        assert_eq!(
            render_to_value_typed("{{ steps }}", &none, &none, None, &untyped).unwrap(),
            json!({})
        );
        assert_eq!(
            render_value(&json!({"n": "{{ steps | length }}"}), &none, &none).unwrap(),
            json!({"n": 0})
        );
        assert_eq!(render("[{{ steps.a.status }}]", &none), "[]");

        let after = vars(&[
            ("steps.a", r#"{"status":"COMPLETED","context":{}}"#),
            ("steps.a.status", "COMPLETED"),
        ]);
        let bare = "{{ steps | length }}|{{ steps | keys | join(',') }}|{{ steps.a.status }}";
        assert_eq!(render(bare, &after), "1|a|COMPLETED");
        assert_eq!(render_template_as_text(bare, &after, &none).unwrap(), "1|a|COMPLETED");
        assert_eq!(
            render_to_value_typed("{{ steps }}", &after, &none, None, &untyped).unwrap(),
            json!({"a": {"status": "COMPLETED", "context": {}}})
        );

        let overridden = vars(&[("steps", "over")]);
        assert_eq!(render("{{ steps }}|{{ steps is mapping }}", &overridden), "over|False");
        assert_eq!(
            render_template_as_text("{{ steps }}|{{ steps is mapping }}", &overridden, &none).unwrap(),
            "over|False"
        );
    }

    /// Codex r2 #2: in text mode (a `kind: postgres` param) a bound key is
    /// its exact text wherever a reference names it, also when it has dotted
    /// children (an object or array result and its fields), while a child
    /// reference, a subscript, a filter, a test, a string literal, a local
    /// name and a raw block keep working as before.
    #[test]
    fn text_mode_keeps_a_parent_s_exact_text_and_its_children() {
        let data = "{ \"id\" : 7,\"ok\":true, \"gone\": null,  \"tags\": [ 1,2 ] }";
        let list = "[ true,null , 1.50 ]";
        let variables = vars(&[
            ("fetch.data", data),
            ("fetch.data.id", "7"),
            ("fetch.data.ok", "true"),
            ("fetch.data.gone", ""),
            ("fetch.data.tags", "[1,2]"),
            ("fetch.data.tags.0", "1"),
            ("fetch.data.tags.1", "2"),
            ("list", list),
            ("list.0", "true"),
            ("list.1", ""),
            ("list.2", "1.50"),
            ("name", "Ann"),
        ]);
        let mut step_results = HashMap::new();
        step_results.insert("fetch".to_string(), data.to_string());
        let text = |t: &str| render_template_as_text(t, &variables, &step_results).unwrap();
        assert_eq!(text("prefix={{ fetch.data }}"), format!("prefix={data}"));
        assert_eq!(text("{{ fetch.data | string }}"), data);
        assert_eq!(text("{{ fetch.data ~ '!' }}"), format!("{data}!"));
        assert_eq!(text("{{- fetch.data -}}"), data);
        assert_eq!(text("{{fetch.data}}{{ fetch.result }}"), format!("{data}{data}"));
        assert_eq!(
            text("id={{ fetch.data.id }} ok={{ fetch.data.ok }} gone=[{{ fetch.data.gone }}]"),
            "id=7 ok=true gone=[]"
        );
        assert_eq!(text("<{{ fetch.data.tags }}>"), "<[1,2]>");
        assert_eq!(text("{{ fetch.data.tags.0 }}+{{ fetch.data.tags.1 }}"), "1+2");
        assert_eq!(text("<{{ list }}>"), format!("<{list}>"));
        assert_eq!(text("{{ list.0 }},[{{ list.1 }}],{{ list.2 }}"), "true,[],1.50");
        // The reference is text (`| length` counts characters); the object
        // of the children is still there for a subscript, and the text
        // parses back with `| fromjson`.
        assert_eq!(text("{{ list | length }}"), "20");
        assert_eq!(text("{{ fetch.data['id'] }}"), "7");
        assert_eq!(text("{{ fetch.data | fromjson | length }}"), "4");
        assert_eq!(
            text("{{ fetch.data is string }} {{ fetch.data is not string }}"),
            "True False"
        );
        assert_eq!(text("{{ 'fetch.data' }}-{{ name | lower }}"), "fetch.data-ann");
        assert_eq!(text("{% if fetch.data == fetch.result %}same{% endif %}"), "same");
        assert_eq!(text("{% set v = fetch.data %}[{{ v }}]"), format!("[{data}]"));
        assert_eq!(text("{% for fetch in ['x'] %}{{ fetch }}{% endfor %}"), "x");
        assert_eq!(
            text("{% for t in fetch.data.tags | fromjson %}{{ t }};{% endfor %}"),
            "1;2;"
        );
        assert_eq!(text("{# {{ fetch.data }} #}{{ name }}"), "Ann");
        assert_eq!(
            text("{% raw %}{{ fetch.data }}{% endraw %}={{ fetch.data.id }}"),
            "{{ fetch.data }}=7"
        );
    }

    /// The old renderer left these as written; minijinja renders them.
    #[test]
    fn migration_unknown_and_unspaced_tokens_render() {
        let variables = vars(&[("workload.a", "A")]);
        let result = render(
            "{{ workload.a }} [{{ missing }}] {{workload.a}} [{{ nope.result }}] {{ workload.a}}",
            &variables,
        );
        assert_eq!(result, "A [] A [] A");
    }

    #[test]
    fn typed_value_follows_the_core_renderer() {
        for (text, want) in [
            ("3", json!(3)),
            ("-2", json!(-2)),
            ("2.5", json!(2.5)),
            ("true", json!(true)),
            ("False", json!(false)),
            ("null", json!(null)),
            ("None", json!(null)),
            ("", json!(null)),
            ("  ", json!(null)),
            (r#"{"a": [1]}"#, json!({"a": [1]})),
            ("[1, \"x\"]", json!([1, "x"])),
            ("{not json}", json!("{not json}")),
            ("TRUE", json!("TRUE")),
            ("n=3", json!("n=3")),
            ("inf", json!("inf")),
        ] {
            assert_eq!(typed_value(text), want, "{text:?}");
        }
    }

    /// Codex r1 P1: the verbatim structure render keeps a lone `{{ obj }}`
    /// holding a `null` field an object (the core's `| tojson` retry), where
    /// typing the plain render would have sent minijinja's map display as a
    /// string; a leaf that stays a string keeps its whitespace and trailing
    /// line break, and so does a rendered key.
    #[test]
    fn verbatim_value_render_keeps_objects_with_null_and_padded_strings() {
        let v = vars(&[
            ("fetch.data", r#"{"next_cursor":null,"items":[1,2]}"#),
            ("pad", "  padded  "),
            ("k", " key "),
            ("n", "41"),
        ]);
        let none = HashMap::new();
        let value = json!({
            "payload": "{{ fetch.data }}",
            "pad": "{{ pad }}",
            "pad_nl": "{{ pad }}\n",
            "literal": "  as written  ",
            "mixed": "  <{{ pad }}>  ",
            "{{ k }}": "{{ n + 1 }}",
            "list": ["{{ fetch.data }}", "{{ pad }}"],
        });
        let got = render_value_verbatim_typed(&value, &v, &none, &untyped).unwrap();
        assert_eq!(
            got,
            json!({
                "payload": {"next_cursor": null, "items": [1, 2]},
                "pad": "  padded  ",
                "pad_nl": "  padded  \n",
                "literal": "  as written  ",
                "mixed": "  <  padded  >  ",
                " key ": 42,
                "list": [{"next_cursor": null, "items": [1, 2]}, "  padded  "],
            })
        );
        assert!(got["payload"]["next_cursor"].is_null());
        // The text-only walk this replaced could not keep the object.
        let old = render_value_with(&json!("{{ fetch.data }}"), &|s| render_template_verbatim(s, &v, &none)).unwrap();
        assert!(old.is_string(), "{old}");
    }

    /// `kind: object_store` strings are text: only a lone expression whose
    /// value is a map or a list changes type.
    #[test]
    fn text_tree_types_only_a_lone_map_or_list() {
        use serde_json::json;
        let variables = vars(&[
            ("workload.id", "007"),
            ("workload.flag", "true"),
            ("workload.text", "{\"a\":  1}"),
            ("workload.doc", "{\"a\":1,\"n\":null}"),
            ("workload.items", "[1,\"x\"]"),
            ("workload.report", "{\"rate\":2.5,\"rows\":[{\"n\":1.5,\"gone\":null}]}"),
            ("workload.marked", "s3cr{{ workload.id }}"),
        ]);
        let typed = |key: &str, text: &str| (key == "workload.text").then(|| J::String(text.to_string()));
        let render = |v: J| render_text_tree_typed(&v, &variables, &HashMap::new(), &typed).unwrap();
        for (template, want) in [
            ("007", json!("007")),
            ("true", json!("true")),
            ("{\"x\": 1}", json!("{\"x\": 1}")),
            ("null", json!("null")),
            ("  padded \n", json!("  padded \n")),
            ("{{ workload.id }}", json!("007")),
            ("{{ workload.text }}", json!("{\"a\":  1}")),
            ("a {{ workload.id }}\n", json!("a 007\n")),
            ("{{ workload.id }}{{ workload.id }}", json!("007007")),
            ("{{ workload.doc }}", json!({"a": 1, "n": null})),
            ("{{- workload.items -}}", json!([1, "x"])),
            (
                "{{ workload.report }}",
                json!({"rate": 2.5, "rows": [{"n": 1.5, "gone": null}]}),
            ),
            ("{{ workload.report.rows.0 }}", json!({"n": 1.5, "gone": null})),
            ("{{ workload.report.rate }}", json!("2.5")),
            ("{{ {'k': {'v': workload.id}} }}", json!({"k": {"v": "007"}})),
            ("{{ workload.doc | tojson }}", json!("{\"a\":1,\"n\":null}")),
            ("{{ workload.items | tojson }}\n", json!("[1,\"x\"]\n")),
            ("{{ workload.missing }}", json!("")),
            ("{{ workload.marked }}", json!("s3cr{{ workload.id }}")),
        ] {
            assert_eq!(render(json!(template)), want, "{template}");
        }
        assert_eq!(
            render(json!({"{{ k }}": ["{{ workload.flag }}", 7, null]}))["{{ k }}"][1],
            json!(7),
            "keys and non-strings are left alone"
        );
        assert!(render_text_tree_typed(&json!("{{ unclosed"), &variables, &HashMap::new(), &typed).is_err());
    }

    /// Codex r1 P2: a computed container holding a null does not print as
    /// JSON; its floats and booleans must still not become strings.
    #[test]
    fn text_tree_keeps_the_types_of_a_computed_container() {
        let variables = vars(&[
            (
                "workload.report",
                "{\"rate\":2.5,\"whole\":2.0,\"n\":7,\"ok\":true,\"off\":false,\"gone\":null,\"text\":\"2.5\"}",
            ),
            ("workload.odd", "{\"q\\\"{{ x }}\\n\":\"a\\\"b\\\\{{ y }}\\n\\u0001\"}"),
        ]);
        let render =
            |template: &str| render_text_tree_typed(&json!(template), &variables, &HashMap::new(), &untyped).unwrap();
        let got = render("{{ {'rate': workload.report.rate, 'gone': workload.report.gone} }}");
        assert_eq!(got["rate"], json!(2.5));
        assert_eq!(got["gone"], J::Null);
        assert_eq!(got, json!({"rate": 2.5, "gone": null}));
        for (template, want) in [
            (
                "{{ {'a': [workload.report, {'r': workload.report.rate}], 'e': {}, 'l': []} }}",
                json!({
                    "a": [
                        {"rate": 2.5, "whole": 2.0, "n": 7, "ok": true, "off": false, "gone": null, "text": "2.5"},
                        {"r": 2.5}
                    ],
                    "e": {},
                    "l": []
                }),
            ),
            (
                "{{ [workload.report.rate * 2, workload.report.ok, none, workload.missing] }}",
                json!([5.0, true, null, null]),
            ),
            (
                "{{ {'ok': workload.report.ok, 'text': workload.report.text, 7: 'k'} }}",
                json!({"ok": true, "text": "2.5", "7": "k"}),
            ),
            (
                "{{ {'odd': workload.odd, 'gone': none} }}",
                json!({"odd": {"q\"{{ x }}\n": "a\"b\\{{ y }}\n\u{1}"}, "gone": null}),
            ),
            (
                "{{ {'nan': 'nan' | float, 'inf': 'inf' | float, 'r': range(2)} }}",
                json!({"nan": null, "inf": null, "r": [0, 1]}),
            ),
        ] {
            assert_eq!(render(template), want, "{template}");
        }
    }

    #[test]
    fn render_value_renders_keys_and_types_leaves() {
        let v = vars(&[("field", "total"), ("count", "3"), ("b", "true")]);
        let none = HashMap::new();
        let value = json!({"{{ field }}": "{{ count }}", "l": ["{{ b }}", 1, null, {"x": "{{ field }}"}]});
        assert_eq!(
            render_value(&value, &v, &none).unwrap(),
            json!({"total": 3, "l": [true, 1, null, {"x": "total"}]})
        );
    }

    /// `render_value` is the core's: a lone `{{ obj }}` whose object holds a
    /// `null` round-trips as JSON (the `| tojson` retry, noetl/ai-meta#89).
    #[test]
    fn render_value_round_trips_null_fields() {
        let v = vars(&[("page", r#"{"next_cursor":null,"limit":10,"events":[{"id":35}]}"#)]);
        let none = HashMap::new();
        assert_eq!(
            render_value(&json!({"p": "{{ page }}", "n": "{{ page.limit + 1 }}"}), &v, &none).unwrap(),
            json!({"p": {"next_cursor": null, "limit": 10, "events": [{"id": 35}]}, "n": 11})
        );
        assert_eq!(
            render_to_value_typed("{{ page }}", &v, &none, None, &untyped).unwrap(),
            json!({"next_cursor": null, "limit": 10, "events": [{"id": 35}]})
        );
    }

    /// Every template renders exactly as the core renderer renders it over
    /// the context [`template_context`] builds, the limited context
    /// included.
    #[test]
    fn parity_with_the_core_renderer() {
        let (v, s) = sample();
        let result = json!({"status": 200, "body": {"next": null, "rows": [1, 2]}});
        let full = template_context(&v, &s, Some(&result), &untyped);
        let core = TemplateRenderer::new();
        for template in [
            "plain text",
            "  padded {{ pw }}  ",
            "{{ name }}",
            "{{ count + 1 }}",
            "{{ flag }} {{ off }}",
            "{{ user.email | upper }}",
            "{{ items | length }}",
            "{{ items | tojson }}",
            "{{ fetch.data.rows | map(attribute='n') | sum }}",
            "{{ result.status }} {{ result.body.rows | join(',') }}",
            "{{ result.body.next | default('end') }}",
            "{% for i in items %}{{ i | upper }}{% if not loop.last %},{% endif %}{% endfor %}",
            "{% if count is number and count > 10 %}big{% endif %}",
            "{{ missing.a.b }}",
            "{{ zip }}{{ pw }}",
            "{{ name.upper() }}",
            "{{ x | nope }}",
            "trailing\n{{ name }}\n",
        ] {
            let raw = render_raw(template, &v, &s, Some(&result), &untyped);
            let trimmed = render_template_with_result(template, &v, &s, Some(&result));
            match (raw, trimmed, core.render(template, &full)) {
                (Ok(a), Ok(t), Ok(b)) => {
                    assert_eq!(a, b, "{template}");
                    assert_eq!(t, b.trim(), "{template}");
                }
                (Err(_), Err(_), Err(_)) => {}
                (a, t, b) => panic!("{template}: {a:?} / {t:?} vs {b:?}"),
            }
            // `render_value` trims a leaf that stays a string.
            let leaf = |v: &J| match v {
                J::String(s) => J::String(s.trim().to_string()),
                other => other.clone(),
            };
            let value = json!({"k": template});
            match (
                render_value_typed(&value, &v, &s, Some(&result), &untyped),
                core.render_value(&value, &full),
            ) {
                (Ok(a), Ok(b)) => assert_eq!(a["k"], leaf(&b["k"]), "{template}"),
                (Err(_), Err(_)) => {}
                (a, b) => panic!("{template}: {a:?} vs {b:?}"),
            }
        }
    }

    #[test]
    fn tokens_with_keeps_plain_text_and_renders_filters() {
        let (v, s) = sample();
        let identity = |x: &str| Some(x.to_string());
        let (out, n) = render_template_tokens_with(
            "{{ zip }} {{ fetch.result }} {{ items | length }} {{ name | upper }} {{ a == 'b' }} {{ missing }}",
            &v,
            &s,
            &identity,
        )
        .unwrap();
        assert_eq!(out, r#"007 {"data":{"id":"42"}} 3 ALICE {{ a == 'b' }} {{ missing }}"#);
        assert_eq!(n, 4);
        // A filter the core refuses falls back to the old reading.
        let (out, n) = render_template_tokens_with("{{ name | shout }}", &v, &s, &identity).unwrap();
        assert_eq!((out.as_str(), n), ("Alice", 1));
        // `wrap` can refuse a value.
        assert_eq!(
            render_template_tokens_with("{{ name }}", &v, &s, &|_| None),
            Err("{{ name }}".to_string())
        );
    }

    #[test]
    fn get_json_path_handles_array_index() {
        let json = json!({"items": [{"id": 42}, {"id": 99}]});
        assert_eq!(get_json_path(&json, "items[0].id"), json!(42));
        assert_eq!(get_json_path(&json, "items[1].id"), json!(99));
    }

    #[test]
    fn json_to_rhai_round_trip_through_rhai_to_json_string() {
        let original = json!({"key": "value"});
        let rhai = json_to_rhai(&original);
        let stringified = rhai_to_json_string(&rhai);
        // Map ordering isn't guaranteed by rhai::Map, just confirm
        // structural shape (one key, one quoted value).
        assert!(stringified.starts_with('{'));
        assert!(stringified.ends_with('}'));
        assert!(stringified.contains("\"key\""));
        assert!(stringified.contains("\"value\""));
    }

    /// Codex r3 #2: a generated private name never equals an identifier the
    /// template spells, so an unbound `__noetl_text_0` stays undefined
    /// instead of reading the rewritten `fetch.data`.
    #[test]
    fn text_mode_private_names_avoid_template_identifiers() {
        let data = r#"{"id":7}"#;
        let variables = vars(&[("fetch.data", data), ("fetch.data.id", "7")]);
        let none = HashMap::new();
        let text = |t: &str| render_template_as_text(t, &variables, &none).unwrap();
        assert_eq!(text("{{ fetch.data }}|{{ __noetl_text_0 }}"), format!("{data}|"));
        assert_eq!(text("{{ __noetl_text_0 }}|{{ fetch.data }}"), format!("|{data}"));
        assert_eq!(
            text("{{ fetch.data }}|{{ __noetl_text_0 }}|{{ __noetl_text__0 }}|{{ fetch.data.id }}"),
            format!("{data}|||7")
        );
    }

    /// Codex r3 #3: a trailing line break stripped by a `-` trim marker on
    /// the last tag stays stripped (as on the server); only the break
    /// minijinja drops by default comes back, in every verbatim caller.
    #[test]
    fn trailing_break_honours_right_trim_markers() {
        let v = vars(&[("v", "x"), ("on", "true")]);
        let none = HashMap::new();
        let verbatim = |t: &str| render_template_verbatim(t, &v, &none).unwrap();
        let text = |t: &str| render_template_as_text(t, &v, &none).unwrap();
        let renders: [&dyn Fn(&str) -> String; 2] = [&verbatim, &text];
        for render in renders {
            assert_eq!(render("{{ v -}}\n"), "x");
            assert_eq!(render("{{ v -}}\r\n"), "x");
            assert_eq!(render("{{ v -}}  \n\n"), "x");
            assert_eq!(render("{% if on %}y{% endif -%}\n"), "y");
            assert_eq!(render("{{ v }}{# note -#}\n"), "x");
            // The default: the break minijinja drops is kept.
            assert_eq!(render("{{ v }}\n"), "x\n");
            assert_eq!(render("{% if on %}y{% endif %}\n"), "y\n");
            assert_eq!(render("{{ v -}} z\n"), "xz\n");
            assert_eq!(render("{{ v }}\r\n"), "x\r\n");
        }
        let value = json!({"trim": "{{ v -}}\n", "keep": "{{ v }}\n", "{{ v -}}\n": "k"});
        let got = render_value_verbatim_typed(&value, &v, &none, &untyped).unwrap();
        assert_eq!(got, json!({"trim": "x", "keep": "x\n", "x": "k"}));
    }

    /// Codex r4 #4: a literal `-}}` / `-%}` / `-#}` after a closed tag is
    /// text, not a trim marker: the break minijinja drops still comes back;
    /// a real trim tag still strips it, in every verbatim caller.
    #[test]
    fn trailing_break_ignores_literal_trim_marker_text() {
        let v = vars(&[("v", "x"), ("on", "true")]);
        let none = HashMap::new();
        let verbatim = |t: &str| render_template_verbatim(t, &v, &none).unwrap();
        let text = |t: &str| render_template_as_text(t, &v, &none).unwrap();
        let renders: [&dyn Fn(&str) -> String; 2] = [&verbatim, &text];
        for render in renders {
            assert_eq!(render("{{ v }} literal -}}\n"), "x literal -}}\n");
            assert_eq!(render("{{ v }} -%}\n"), "x -%}\n");
            assert_eq!(render("{{ v }} -#}\r\n"), "x -#}\r\n");
            assert_eq!(render("{{ v }}{{ '-}}' }}\n"), "x-}}\n");
            // Real trim tags still strip it.
            assert_eq!(render("{{ v -}}\n"), "x");
            assert_eq!(render("{% if on %}y{% endif -%}\n"), "y");
            assert_eq!(render("{{ v }}{# -#}\n"), "x");
            assert_eq!(render("{{ v }}{# note }} -#}\n"), "x");
        }
        let value = json!({"lit": "{{ v }} literal -}}\n", "trim": "{{ v -}}\n"});
        let got = render_value_verbatim_typed(&value, &v, &none, &untyped).unwrap();
        assert_eq!(got, json!({"lit": "x literal -}}\n", "trim": "x"}));
        assert!(ends_with_right_trim("{% raw %}{{ v }}{% endraw -%}"));
        assert!(!ends_with_right_trim("{% raw %}{{ v -}}{% endraw %} -}}"));
    }

    /// Codex r4 #2: a statement keyword is never rewritten as a reference,
    /// even when the context binds a key of that name with dotted children;
    /// such a key still reads as an ordinary operand (`{{ set }}`,
    /// `{% if set %}`).
    #[test]
    fn text_mode_never_rewrites_statement_keywords() {
        let variables = vars(&[
            ("for", r#"{"a":1}"#),
            ("for.a", "1"),
            ("set", r#"{"b":2}"#),
            ("set.b", "2"),
            ("endfor", r#"{"c":3}"#),
            ("endfor.c", "3"),
            ("endset", r#"{"d":4}"#),
            ("endset.d", "4"),
            ("items", r#"["p","q"]"#),
        ]);
        let none = HashMap::new();
        let text = |t: &str| render_template_as_text(t, &variables, &none).unwrap();
        assert_eq!(text("{% for x in items | fromjson %}{{ x }}{% endfor %}"), "pq");
        assert_eq!(text("{% set y = 1 %}{{ y }}"), "1");
        assert_eq!(text("{% set z %}in{% endset %}{{ z }}"), "in");
        assert_eq!(
            text("{{ set }}|{% if set %}yes{% endif %}|{{ set.b }}|{{ endfor.c }}|{{ for.a }}"),
            r#"{"b":2}|yes|2|3|1"#
        );
        assert_eq!(
            text("{% for x in items | fromjson %}{{ x }}{{ set.b }}{% endfor %}{% set y = for.a %}{{ y }}"),
            "p2q21"
        );
    }

    /// Codex r4 #3: a name a statement defines is local only inside its
    /// scope; outside it, a bound key of the same name with dotted children
    /// is its exact text.
    #[test]
    fn text_mode_locals_shadow_only_inside_their_scope() {
        let row = r#"{"a":1}"#;
        let variables = vars(&[("row", row), ("row.a", "1"), ("rows", r#"["x","y"]"#)]);
        let none = HashMap::new();
        let text = |t: &str| render_template_as_text(t, &variables, &none).unwrap();
        assert_eq!(
            text("{{ row }}{% for row in rows | fromjson %}{{ row }}{% endfor %}{{ row }}"),
            format!("{row}xy{row}")
        );
        assert_eq!(
            text("{% for row in rows | fromjson if row != 'x' %}{{ row }}{% endfor %}"),
            "y"
        );
        assert_eq!(text("{% for row in [] %}{% else %}{{ row }}{% endfor %}"), row);
        assert_eq!(
            text("{{ row }}|{% set row = 'local' %}{{ row }}"),
            format!("{row}|local")
        );
        assert_eq!(
            text("{% for i in [1] %}{% set row = 'in' %}{{ row }}{% endfor %}|{{ row }}"),
            format!("in|{row}")
        );
        assert_eq!(
            text("{% if true %}{% set row = 'leaks' %}{% endif %}{{ row }}"),
            "leaks"
        );
        // Codex r11 #4: another branch reads the context.
        assert_eq!(
            text("{% if false %}{% set row = 'x' %}{% else %}{{ row }}{% endif %}"),
            row
        );
        // Codex r11 #2: a call block's callable reads the context.
        let call = "{% macro w(x) %}{{ x }}|{{ caller(2) }}{% endmacro %}{% call(row) w(row) %}{{ row }}{% endcall %}";
        assert_eq!(text(call), format!("{row}|2"));
        assert_eq!(
            text("{% with row = 'w' %}{{ row }}{% endwith %}|{{ row }}|{{ row.a }}"),
            format!("w|{row}|1")
        );
        assert_eq!(text("{% set row = row %}{{ row }}"), row);
    }

    /// Codex r13: a name an `{% if %}` branch may assign is read at run time.
    /// When no assignment ran, a reference rooted at it is the bound key's
    /// exact text, odd spacing included; when one ran, it reads the local.
    /// A local on every path still reads the local, and the dsl scanners
    /// (sure locals only) are unchanged.
    #[test]
    fn text_mode_conditional_locals_keep_exact_text_when_not_assigned() {
        let data = r#"{ "id" :  7,"n":"x" }"#;
        let variables = vars(&[
            ("fetch.data", data),
            ("fetch.data.id", "7"),
            ("fetch.data.n", "x"),
            ("v", "  42  "),
        ]);
        let steps = vars(&[("load", "007")]);
        let text = |t: &str| render_template_as_text(t, &variables, &steps).unwrap();
        let cond = |flag: &str, set: &str, read: &str| text(&format!("{{% if {flag} %}}{set}{{% endif %}}{read}"));
        let read = "{{ fetch.data }}";
        // The Codex example, both ways.
        let empty = "{% set fetch = {} %}";
        assert_eq!(cond("false", empty, read), data);
        assert_eq!(cond("true", empty, read), "");
        let local = "{% set fetch = {'data': 'L'} %}";
        assert_eq!(cond("false", local, "<{{ fetch.data }}>"), format!("<{data}>"));
        assert_eq!(cond("true", local, "<{{ fetch.data }}>"), "<L>");
        let length = "{{ fetch.data | length }}";
        assert_eq!(cond("false", local, length), data.len().to_string());
        assert_eq!(cond("true", local, length), "1");
        let child = "{{ fetch.data ~ '!' }}|{{ fetch.data.id }}";
        assert_eq!(cond("false", local, child), format!("{data}!|7"));
        assert_eq!(cond("false", local, "{{ (fetch.data | fromjson).n }}"), "x");
        let defined = "{% if fetch.data is defined %}d{% endif %}";
        assert_eq!(cond("false", local, defined), "d");
        // `elif` without `else`, a macro or a destructuring in a branch.
        assert_eq!(cond("false", &format!("{{% elif false %}}{local}"), read), data);
        assert_eq!(cond("false", &format!("{{% elif true %}}{local}"), read), "L");
        let macro_ = "{% macro fetch() %}m{% endmacro %}";
        assert_eq!(cond("false", macro_, read), data);
        let pair = "{% set (fetch, other) = ({'data': 'd'}, 2) %}";
        assert_eq!(cond("false", pair, read), data);
        assert_eq!(cond("true", pair, read), "d");
        // Per iteration: only the iteration whose branch ran reads the local.
        let body = format!("{{% if i == 2 %}}{local}{{% endif %}}{read};");
        let looped = text(&format!("{{% for i in [1, 2] %}}{body}{{% endfor %}}"));
        assert_eq!(looped, format!("{data};L;"));
        // A local on every path reads the local.
        let sure = format!("{local}{{% if false %}}{{% set fetch = 1 %}}{{% endif %}}{read}");
        assert_eq!(text(&sure), "L");
        // Non-object bindings: a plain key and a step result.
        let plain = "{% set v = 1 %}";
        assert_eq!(cond("false", plain, "[{{ v }}]"), "[  42  ]");
        assert_eq!(cond("true", plain, "[{{ v }}]"), "[1]");
        let result = "{% set load = {'result': 'L'} %}";
        assert_eq!(cond("false", result, "[{{ load.result }}]"), "[007]");
        assert_eq!(cond("true", result, "[{{ load.result }}]"), "[L]");
        // The static scanners read sure locals only.
        let template = "{% if c %}{% set fetch = {} %}{% endif %}{{ fetch.data }}";
        let tags = scan_tags(template);
        let at = template.rfind("{{").unwrap();
        let locals = template_locals(template, &tags);
        assert!(locals.shadows("fetch", at) && !locals.surely_shadows("fetch", at));
        assert!(locals.names_at(at).is_empty());
    }

    /// Unicode keys (codex r6 #1).  The core renderer's minijinja is built
    /// without its `unicode` feature, as on the server (`noetl-server`,
    /// `noetl-orchestrate-core` and `noetl-tools` all leave it off), so its
    /// lexer reads ASCII identifiers only: `{{ café }}`, `{% if café %}` and
    /// `{{ ctx.café }}` are syntax errors on both sides, while a subscript
    /// reads the key.  The scanners that pick context roots follow the
    /// renderer ([`UNICODE_IDENTIFIERS`]), so the subscript forms always find
    /// their root and the bare forms fail the server's way.
    #[test]
    fn unicode_keys_follow_the_renderer_identifiers() {
        assert!(
            !*UNICODE_IDENTIFIERS,
            "minijinja now lexes Unicode identifiers: the server does not (parity)"
        );
        let variables = vars(&[
            ("café", "crème"),
            ("workload.café", "crème"),
            ("имя", "Аня"),
            ("workload.имя", "Аня"),
            ("ctx.café", "latte"),
            ("ctx.имя", "Борис"),
            ("doc", r#"{"outer":{"café":{"имя":"deep"}},"n":1}"#),
        ]);
        let none = HashMap::new();
        let r = |t: &str| render_template(t, &variables, &none);
        assert_eq!(r("{{ workload['café'] }}").unwrap(), "crème");
        assert_eq!(r("{{ workload['имя'] }}").unwrap(), "Аня");
        assert_eq!(r("{{ ctx['café'] }}-{{ ctx['имя'] }}").unwrap(), "latte-Борис");
        assert_eq!(r("{% if workload['café'] %}yes{% endif %}").unwrap(), "yes");
        assert_eq!(r("{{ workload['café'] is defined }}").unwrap(), "True");
        assert_eq!(r("{{ doc.outer['café']['имя'] }}").unwrap(), "deep");
        assert_eq!(r("{{ doc['outer']['café']['имя'] | upper }}").unwrap(), "DEEP");
        // Unicode text and keys in the data itself are untouched.
        assert_eq!(r("{{ workload['имя'] }} — café").unwrap(), "Аня — café");
        let input = json!({"café": "{{ ctx['имя'] }}"});
        let value = render_value(&input, &variables, &none).unwrap();
        assert_eq!(value, json!({"café": "Борис"}));
        for template in [
            "{{ café }}",
            "{% if café %}yes{% endif %}",
            "{{ ctx.café }}",
            "{{ имя }}",
            "{% if имя %}yes{% endif %}",
            "{{ ctx.имя }}",
        ] {
            let err = r(template).unwrap_err().to_string();
            assert!(err.contains("unexpected character"), "{template}: {err}");
            let err = render_template_as_text(template, &variables, &none).unwrap_err();
            let err = err.to_string();
            assert!(err.contains("unexpected character"), "{template} (text): {err}");
        }
        // The postgres text mode reads the subscript forms as well.
        let text = |t: &str| render_template_as_text(t, &variables, &none).unwrap();
        assert_eq!(text("{{ ctx['café'] }}/{{ workload['имя'] }}"), "latte/Аня");
        // The root scan splits words exactly where the lexer does.
        let mut names = HashSet::new();
        referenced_names("{{ ctx['café'] }} имя x1 9abc _y", &mut names);
        let mut names: Vec<_> = names.into_iter().collect();
        names.sort();
        assert_eq!(names, ["_y", "caf", "ctx", "x1"]);
    }

    /// A raw block ends at its actual `{% endraw %}` tag, not at the word
    /// `endraw` inside it (codex r6 #3): the literal text, tags included,
    /// reaches the database byte for byte.
    #[test]
    fn raw_block_ends_at_the_actual_endraw_tag() {
        let data = r#"{"id":7}"#;
        let variables = vars(&[("x", "1"), ("fetch.data", data), ("fetch.data.id", "7")]);
        let none = HashMap::new();
        let text = |t: &str| render_template_as_text(t, &variables, &none).unwrap();
        assert_eq!(
            text("{% raw %}endraw {% if x %}{{ fetch.data }}{% endif %}{% endraw %}"),
            "endraw {% if x %}{{ fetch.data }}{% endif %}"
        );
        assert_eq!(
            text("{% raw %}a {% endrawx %} {{ fetch.data }}{% endraw %}={{ fetch.data.id }}"),
            "a {% endrawx %} {{ fetch.data }}=7"
        );
        assert_eq!(
            text("{%- raw -%} endraw {{ fetch.data }} {%- endraw -%} |{{ fetch.data.id }}"),
            "endraw {{ fetch.data }}|7"
        );
        assert_eq!(
            text("{% raw +%}{{ fetch.data }}{%+endraw%}{{ fetch.data }}"),
            format!("{{{{ fetch.data }}}}{data}")
        );
        let template = "{% raw %}endraw {% if x %}{{ v }}{% endif %}{%- endraw %}{{ v }}";
        let kinds: Vec<_> = scan_tags(template)
            .iter()
            .map(|t| (t.kind, &template[t.start..t.end]))
            .collect();
        assert_eq!(
            kinds,
            [
                (TagKind::Raw, " raw "),
                (TagKind::Raw, "- endraw "),
                (TagKind::Expression, " v "),
            ]
        );
    }

    /// Codex r7 #1: only a chain minijinja parses as a plain lookup takes
    /// the lone-reference shortcut.  A literal stays the literal even with a
    /// workload key of that name, and an integer followed by a name is the
    /// syntax error it is on the server, alone or inside a larger template.
    #[test]
    fn lone_text_reference_shortcut_is_a_plain_lookup_only() {
        let data = "{ \"id\" : 7,  \"ok\": true }";
        let variables = vars(&[
            ("true", "user text"),
            ("false", "user text"),
            ("none", "user text"),
            ("None", "user text"),
            ("obj.1field", "bypass"),
            ("fetch.data", data),
            ("fetch.data.id", "7"),
            ("fetch.data.ok", "true"),
            ("list.0", "first"),
        ]);
        let none = HashMap::new();
        let text = |t: &str| render_template_as_text(t, &variables, &none).unwrap();
        for literal in ["{{ true }}", "{{ false }}", "{{ none }}", "{{ None }}"] {
            let plain = render_template_as_text(literal, &none, &none).unwrap();
            assert_eq!(text(literal), plain, "{literal}");
            assert_ne!(text(literal), "user text", "{literal}");
            assert_eq!(lone_bound_text(literal, &variables, &none), None, "{literal}");
        }
        assert_eq!(text("{{ true }}"), "True");
        assert_eq!(text("{{ false }}"), "False");
        for template in ["{{ obj.1field }}", "x={{ obj.1field }}", "{{ obj.1field ~ '' }}"] {
            assert!(
                render_template_as_text(template, &variables, &none).is_err(),
                "{template}"
            );
        }
        assert_eq!(lone_bound_text("{{ obj.1field }}", &variables, &none), None);
        assert_eq!(lone_bound_text("{{ fetch.data.0.1 }}", &variables, &none), None);
        // A plain reference is still the key's bound text byte for byte.
        assert_eq!(lone_bound_text("{{ fetch.data }}", &variables, &none), Some(data));
        assert_eq!(text("{{ fetch.data }}"), data);
        assert_eq!(text("{{fetch.data}}"), data);
        assert_eq!(text("{{ fetch.data.id }}"), "7");
        assert_eq!(text("{{ list.0 }}"), "first");
    }

    /// Codex r7 #2: a macro's (or a call block's) default values are
    /// expressions, so a bound key there is its exact text, while the
    /// parameter names themselves are never rewritten.
    #[test]
    fn text_mode_rewrites_macro_default_references() {
        let data = "{ \"id\" : 7,\"ok\":true, \"gone\": null }";
        let x = r#"{"a":1}"#;
        let variables = vars(&[
            ("fetch.data", data),
            ("fetch.data.id", "7"),
            ("fetch.data.ok", "true"),
            ("fetch.data.gone", ""),
            ("x", x),
            ("x.a", "1"),
        ]);
        let none = HashMap::new();
        let text = |t: &str| render_template_as_text(t, &variables, &none).unwrap();
        let defaulted = "{% macro m(x=fetch.data) %}{{ x }}{% endmacro %}{{ m() }}";
        assert_eq!(text(defaulted), data);
        let given = "{% macro m(x=fetch.data) %}{{ x }}{% endmacro %}{{ m('given') }}|{{ x }}";
        assert_eq!(text(given), format!("given|{x}"));
        let several = "{% macro m(a, b=fetch.data.id, c=fetch.data ~ '!') %}{{ a }}-{{ b }}-{{ c }}{% endmacro %}";
        assert_eq!(text(&format!("{several}{{{{ m(1) }}}}")), format!("1-7-{data}!"));
        let bare = "{% macro m(x) %}[{{ x }}]{% endmacro %}{{ m('p') }}";
        assert_eq!(text(bare), "[p]");
        let call = "{% macro w() %}{{ caller() }}{% endmacro %}{% call(v=fetch.data) w() %}{{ v }}{% endcall %}";
        assert_eq!(text(call), data);
    }

    /// Codex r8 #2: the dialect scanners read every expression the renderer
    /// evaluates: `{{ … }}` bodies and the operands of `{% if %}`, `elif`,
    /// `for`, `set`, macro defaults, ... (never a statement's head or the
    /// names it declares), without the trim markers; comments and raw
    /// blocks are skipped.
    #[test]
    fn expression_texts_include_statement_operands() {
        assert_eq!(
            expression_texts("{% if call.execution_id %}a{% elif b.x -%}b{% endif %}{{- c.y -}}"),
            [" call.execution_id ", " b.x ", " c.y "]
        );
        assert_eq!(
            expression_texts("{% for row in q.rows %}{{ row }}{% endfor %}{% set v = s.data %}"),
            [" q.rows ", " row ", " s.data "]
        );
        assert_eq!(
            expression_texts("{# {{ a.b }} {% if c %} #}{% raw %}{{ d }}{% if e %}{% endraw %}{{ '}}' ~ f }}"),
            [" '}}' ~ f "]
        );
        assert_eq!(
            expression_texts("{% macro m(x=fetch.data) %}{% endmacro %}{% set y %}z{% endset %}"),
            ["fetch.data"]
        );
        assert_eq!(
            expression_texts("{% for r in q.rows if r.ok -%}{% endfor %}{% with a = b.c, d = e %}{% endwith %}"),
            [" q.rows ", " r.ok ", " b.c", " e "]
        );
        assert!(expression_texts("plain {{ unclosed").is_empty());
    }

    /// Codex r10 #1: each expression comes with the template locals in
    /// scope where it is evaluated, so the dialect scanners never take a
    /// loop variable, a `set` / `with` name or a macro parameter for a
    /// workflow result; outside its scope the name is the context's again.
    #[test]
    fn scoped_expression_texts_carry_the_locals_in_scope() {
        let none: Vec<&str> = Vec::new();
        assert_eq!(
            scoped_expression_texts("{% for c in rows if c.ok %}{{ c.id }}{% else %}{{ c.x }}{% endfor %}{{ c.y }}"),
            [
                (" rows ", none.clone()),
                (" c.ok ", vec!["c"]),
                (" c.id ", vec!["c", "loop"]),
                (" c.x ", none.clone()),
                (" c.y ", none.clone()),
            ]
        );
        assert_eq!(
            scoped_expression_texts("{% macro m(a, b=a.x) %}{{ a }}{% endmacro %}{{ m(1) }}{{ a }}"),
            [
                ("a.x", vec!["a", "b"]),
                (" a ", vec!["a", "b", "m"]),
                (" m(1) ", vec!["m"]),
                (" a ", vec!["m"]),
            ]
        );
        assert_eq!(
            scoped_expression_texts("{% with x = y %}{{ x }}{% endwith %}{% set z = z %}{{ z }}"),
            [
                (" y ", none.clone()),
                (" x ", vec!["x"]),
                (" z ", none.clone()),
                (" z ", vec!["z"]),
            ]
        );
        assert_eq!(
            scoped_expression_texts("{% for i in [1] %}{% set s = i %}{% endfor %}{{ s }}"),
            [(" [1] ", none.clone()), (" i ", vec!["i", "loop"]), (" s ", none)]
        );
    }

    /// Codex r11 #2: a call block's callable is evaluated in the enclosing
    /// frame, so its parameters are locals in its defaults and body only.
    /// Codex r11 #3: every name of a destructuring target (`set`, `for`,
    /// `with`) is a local.
    #[test]
    fn call_callables_and_destructuring_targets_are_scoped() {
        let none: Vec<&str> = Vec::new();
        assert_eq!(
            scoped_expression_texts("{% call(c, d=c.z) w(c.x) %}{{ c.y }}{% endcall %}"),
            [
                ("c.z", vec!["c", "d"]),
                (" w(c.x) ", none.clone()),
                (" c.y ", vec!["c", "d"]),
            ]
        );
        assert_eq!(
            scoped_expression_texts("{% set (c, (d, e)) = (1, (2, 3)) %}{{ c }}{% set f.g = 4 %}"),
            [
                (" (1, (2, 3)) ", none.clone()),
                (" c ", vec!["c", "d", "e"]),
                (" 4 ", vec!["c", "d", "e"]),
            ]
        );
        assert_eq!(
            scoped_expression_texts("{% for (k, v) in items %}{{ k }}{% endfor %}"),
            [(" items ", none.clone()), (" k ", vec!["k", "v", "loop"])]
        );
        assert_eq!(
            scoped_expression_texts("{% with (a, b) = p %}{{ a }}{% endwith %}"),
            [(" p ", none), (" a ", vec!["a", "b"])]
        );
    }

    /// Codex r11 #4: an assignment in an `{% if %}` branch is a local to the
    /// end of that branch; after the `{% endif %}` only when every branch
    /// assigns it (an `{% else %}` included), or it was assigned before.
    #[test]
    fn conditional_assignments_are_locals_only_where_they_ran() {
        let none: Vec<&str> = Vec::new();
        let last = |t: &'static str| scoped_expression_texts(t).pop().unwrap().1;
        assert_eq!(
            scoped_expression_texts("{% if f %}{% set c = 1 %}{{ c }}{% else %}{{ c }}{% endif %}{{ c }}"),
            [
                (" f ", none.clone()),
                (" 1 ", none.clone()),
                (" c ", vec!["c"]),
                (" c ", none.clone()),
                (" c ", none.clone()),
            ]
        );
        for quiet in [
            "{% if f %}{% set c = 1 %}{% else %}{% set c = 2 %}{% endif %}{{ c }}",
            "{% if f %}{% set c = 1 %}{% elif g %}{% set c = 2 %}{% else %}{% set c = 3 %}{% endif %}{{ c }}",
            "{% set c = 0 %}{% if f %}{% set d = 1 %}{% endif %}{{ c }}",
            concat!(
                "{% if f %}{% if g %}{% set c = 1 %}{% else %}{% set c %}2{% endset %}{% endif %}",
                "{% else %}{% set c = 3 %}{% endif %}{{ c }}"
            ),
        ] {
            assert_eq!(last(quiet), vec!["c"], "{quiet}");
        }
        for reported in [
            "{% if f %}{% set c = 1 %}{% endif %}{{ c }}",
            "{% if f %}{% set c = 1 %}{% else %}{% set d = 2 %}{% endif %}{{ c }}",
            "{% if f %}{% set c = 1 %}{% elif g %}{% set c = 2 %}{% endif %}{{ c }}",
            "{% if f %}{% if g %}{% set c = 1 %}{% endif %}{% else %}{% set c = 3 %}{% endif %}{{ c }}",
            "{% if f %}{% macro c() %}{% endmacro %}{% endif %}{{ c }}",
            "{% for i in x %}{% else %}{% set c = 1 %}{% endfor %}{{ c }}",
        ] {
            assert_eq!(last(reported), none, "{reported}");
        }
    }

    /// Codex r10 #3: a declared macro's name is a template local from its
    /// `{% endmacro %}` to the end of the enclosing scope (and, through the
    /// macro's closure, inside its own body), so text mode never rewrites a
    /// reference to it to a same-named context object's text; before the
    /// declaration, or outside the block that declares it, the name is the
    /// context's.
    #[test]
    fn text_mode_macro_names_are_locals() {
        let m = r#"{"a":1}"#;
        let variables = vars(&[("m", m), ("m.a", "1")]);
        let none = HashMap::new();
        let text = |t: &str| render_template_as_text(t, &variables, &none).unwrap();
        assert_eq!(
            text("{{ m is string }}|{% macro m(x) %}[{{ x }}]{% endmacro %}{{ m is string }}|{{ m(1) }}"),
            "True|False|[1]"
        );
        assert_eq!(
            text("{% for i in [1] %}{% macro m() %}{% endmacro %}{{ m is string }}{% endfor %}|{{ m is string }}"),
            "False|True"
        );
        assert_eq!(
            text("{% macro m(n) %}{{ m is string }}{% endmacro %}{{ m(1) }}"),
            "False"
        );
        assert_eq!(text("{{ m }}"), m);
    }

    /// Codex r10 #3: imported names (`{% import … as m %}`, `{% from …
    /// import a as m, b %}`) and declared macro names are locals in the
    /// enclosing scope from the end of their tag.
    #[test]
    fn imported_and_macro_names_are_scoped_locals() {
        // Whether `name` is a local at the template's last `{{ … }}`.
        let shadows = |t: &str, name: &str| {
            let tags = scan_tags(t);
            template_locals(t, &tags).shadows(name, t.rfind("{{").unwrap())
        };
        assert!(shadows("{% import 'lib' as m %}{{ m }}", "m"));
        assert!(!shadows("{{ m }}{% import 'lib' as m %}", "m"));
        let from = "{% from 'lib' import a as m, b with context %}{{ x }}";
        assert!(shadows(from, "m") && shadows(from, "b"));
        assert!(!shadows(from, "a") && !shadows(from, "context"));
        assert!(!shadows(
            "{% for i in x %}{% import 'lib' as m %}{% endfor %}{{ m }}",
            "m"
        ));
        assert!(shadows("{% macro m() %}{% endmacro %}{{ m }}", "m"));
        assert!(shadows(
            "{% if c %}{% macro m() %}{% endmacro %}{% endif %}{{ m }}",
            "m"
        ));
        assert!(!shadows(
            "{% block b %}{% macro m() %}{% endmacro %}{% endblock %}{{ m }}",
            "m"
        ));
    }
}
