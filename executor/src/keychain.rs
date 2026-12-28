//! Root `keychain:` resolution for the CLI local runtime.
//!
//! Mirrors the distributed path (server `services/credential.rs` and
//! `secrets/resolver.rs`, worker `executor/keychain_namespace.rs`): a step that
//! references `{{ keychain.<alias>... }}` gets `<alias>` resolved when the step
//! runs (lazily, once per run), in the server's order:
//!
//! 1. a stored credential named `<alias>` (locally: the local credential store,
//!    `NOETL_CREDENTIAL_<ALIAS>` or the credentials file; a `gsm://` value is
//!    dereferenced);
//! 2. the playbook's `keychain:` entry named `<alias>`:
//!    - no `provider:` but `credential: <ref>` (the server's credential
//!      indirection): `<ref>` is rendered and read from the local store;
//!    - `provider: gcp` with `map:`: each value is a rendered Secret Manager
//!      path, fetched with Application Default Credentials; the entry is the
//!      object `{key: secret}`;
//!    - `provider: gcp` without `map:`: the single secret named by the entry;
//!    - any other provider (`aws`, `azure`, `vault`, `k8s`) is refused with an
//!      error naming the alternatives.
//!
//! Unlike the worker's lenient default, an alias that does not resolve is an
//! error (the worker's `NOETL_KEYCHAIN_STRICT=1` behaviour): an unresolved
//! `{{ keychain.* }}` would otherwise reach the tool as literal text.
//!
//! Every resolved leaf is registered with the run's [`crate::secret_scrubber`],
//! so it never appears in printed output, errors, events or persisted state.
//! Error messages name aliases, keys and secret paths, never values.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use serde_json::Value;

/// One root `keychain:` entry: the fields of the server's `KeychainDef` that
/// the local runtime reads.
#[derive(Debug, Clone, Default)]
pub struct KeychainSpec {
    pub name: String,
    pub provider: Option<String>,
    pub credential: Option<String>,
    pub map: Option<BTreeMap<String, String>>,
    pub region: Option<String>,
    /// `none` (default), `advisory` or `strict`.
    pub residency: String,
    pub allowed_regions: Vec<String>,
}

/// Providers the server supports that the local runtime cannot reach.
pub const UNSUPPORTED_PROVIDERS: &[&str] = &["aws", "azure", "vault", "k8s"];

/// Why an entry cannot resolve locally, or `None` when it can (load-time
/// check, for the `local_runtime` finding).
pub fn unsupported_reason(spec: &KeychainSpec) -> Option<String> {
    match spec.provider.as_deref().map(str::trim) {
        Some("gcp") => None,
        Some(p) if UNSUPPORTED_PROVIDERS.contains(&p) => Some(format!(
            "`provider: {p}` is not available in the local runtime (only `gcp`, through Application Default \
             Credentials); store the value with `noetl credential set {}` (or {}), or run it with \
             `--runtime distributed`",
            spec.name,
            crate::local_credentials::env_var(&spec.name)
        )),
        Some(p) => Some(format!(
            "unknown keychain `provider: {p}` (the server supports gcp, aws, azure, vault, k8s)"
        )),
        None if spec.credential.as_deref().is_some_and(|c| !c.trim().is_empty()) => None,
        None => Some(
            "the entry has neither `provider:` nor `credential:`, so nothing resolves it (the server does not \
             read `kind`, `endpoint`, `method`, `headers` or `data` on an entry either); a local credential \
             with the same name still resolves it"
                .to_string(),
        ),
    }
}

/// The distinct aliases referenced as `keychain.<alias>` inside the template blocks
/// (`{{ … }}`, `{% … %}`) of `src`, with the worker's rule that `keychain` is a
/// standalone token.  Plain text such as `https://keychain.example.com` is not a
/// reference.
///
/// `src` may be a serialized step (JSON), where the quotes inside a template are
/// escaped, so string literals, comments and raw blocks are not told apart: for
/// the text of one template as written, use [`evaluated_aliases`].
pub fn referenced_aliases(src: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = src;
    while let Some(open) = rest.find("{{").into_iter().chain(rest.find("{%")).min() {
        let close_tok = if rest[open..].starts_with("{{") { "}}" } else { "%}" };
        let body = &rest[open + 2..];
        let end = body.find(close_tok).unwrap_or(body.len());
        scan_expression(&body[..end], &mut out);
        rest = &body[(end + close_tok.len()).min(body.len())..];
    }
    out
}

fn scan_expression(src: &str, out: &mut BTreeSet<String>) {
    const NEEDLE: &str = "keychain.";
    let bytes = src.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = src[from..].find(NEEDLE) {
        let start = from + rel;
        from = start + NEEDLE.len();
        if start > 0 {
            let prev = bytes[start - 1];
            if prev == b'_' || prev == b'.' || prev.is_ascii_alphanumeric() {
                continue;
            }
        }
        let mut end = from;
        while end < bytes.len() && (bytes[end] == b'_' || bytes[end] == b'-' || bytes[end].is_ascii_alphanumeric()) {
            end += 1;
        }
        if end > from {
            out.insert(src[from..end].to_string());
        }
    }
}

/// The distinct aliases that rendering `template` (one template, as written)
/// reads from the `keychain` namespace: `keychain.<alias>` and
/// `keychain['<alias>']` in the expressions the renderer evaluates
/// ([`crate::template::scoped_expression_texts`]).  Comments, `{% raw %}` blocks
/// and string literals are data, and a template local named `keychain` is not the
/// namespace.
pub fn evaluated_aliases(template: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (text, locals) in crate::template::scoped_expression_texts(template) {
        if !locals.contains(&"keychain") {
            scan_evaluated(text, &mut out);
        }
    }
    out
}

/// The aliases an expression reads, its string literals skipped.
fn scan_evaluated(text: &str, out: &mut BTreeSet<String>) {
    let bytes = text.as_bytes();
    let is_word = |b: u8| b == b'_' || b.is_ascii_alphanumeric();
    // The last byte before `i` that is not whitespace.
    let mut prev = 0u8;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            i = crate::template::skip_string_literal(bytes, i, bytes.len());
            prev = b;
        } else if is_word(b) {
            let start = i;
            while i < bytes.len() && is_word(bytes[i]) {
                i += 1;
            }
            if &text[start..i] == "keychain" && prev != b'.' {
                out.extend(alias_after(&text[i..]).map(str::to_string));
            }
            prev = b;
        } else {
            if !b.is_ascii_whitespace() {
                prev = b;
            }
            i += 1;
        }
    }
}

/// The alias `rest`, the text just past a `keychain` token, selects: `.<alias>`
/// or `['<alias>']`.  The dot form is an identifier, so it ends at a `-`, which
/// the renderer reads as a minus (`keychain.a-b.value` is `keychain.a - b.value`);
/// a hyphenated alias needs the subscript.
fn alias_after(rest: &str) -> Option<&str> {
    let rest = rest.trim_start();
    if let Some(name) = rest.strip_prefix('.') {
        let name = name.trim_start();
        let end = name
            .find(|c: char| c != '_' && !c.is_ascii_alphanumeric())
            .unwrap_or(name.len());
        return (end > 0).then(|| &name[..end]);
    }
    let key = rest.strip_prefix('[')?.trim_start();
    if !key.starts_with(['"', '\'']) {
        return None;
    }
    let end = crate::template::skip_string_literal(key.as_bytes(), 0, key.len());
    let alias = key.get(1..end - 1)?;
    let lone = key[end..].trim_start().starts_with(']');
    (lone && !alias.is_empty() && !alias.contains('\\')).then_some(alias)
}

/// The server's `structured_or_string`: a JSON object payload is the
/// credential object (a `data` object is unwrapped, any other `data` is dropped);
/// anything else stays a string.
pub fn structured_or_string(payload: &str) -> Value {
    let trimmed = payload.trim();
    if !trimmed.starts_with('{') {
        return Value::String(payload.to_string());
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(mut o)) => match o.remove("data") {
            Some(d @ Value::Object(_)) => d,
            _ => Value::Object(o),
        },
        _ => Value::String(payload.to_string()),
    }
}

/// Register every string leaf (and every number of 6+ digits, the
/// scrubber's minimum) of `value` with
/// the run's scrubber.
pub fn register_secret_leaves(value: &Value) {
    match value {
        Value::String(s) => {
            if !s.trim().is_empty() {
                crate::secret_scrubber::register(s);
            }
        }
        Value::Number(n) => {
            let s = n.to_string();
            if s.len() >= 6 {
                crate::secret_scrubber::register(&s);
            }
        }
        Value::Object(m) => m.values().for_each(register_secret_leaves),
        Value::Array(a) => a.iter().for_each(register_secret_leaves),
        _ => {}
    }
}

/// Resolves keychain aliases for one run.  `render` renders a template (an
/// entry's `credential:` / `map` values) against the run's context.
pub struct Resolver<'a> {
    pub entries: &'a [KeychainSpec],
    pub render: &'a dyn Fn(&str) -> Result<String>,
    /// Secret Manager access (injected by tests).
    pub fetcher: crate::gsm_credentials::Fetcher<'a>,
    /// Local credential store lookup: `Ok(None)` when the alias is not set.
    pub local: &'a dyn Fn(&str) -> Result<Option<String>>,
}

/// [`Resolver::resolve`] with the real Secret Manager and credential store.
pub fn resolve(entries: &[KeychainSpec], alias: &str, render: &dyn Fn(&str) -> Result<String>) -> Result<Value> {
    Resolver {
        entries,
        render,
        fetcher: &crate::gsm_credentials::fetch,
        local: &local_store,
    }
    .resolve(alias)
}

/// The local credential store; `None` when `alias` is not set there.
pub fn local_store(alias: &str) -> Result<Option<String>> {
    if crate::local_credentials::validate_alias(alias).is_err() || !crate::local_credentials::is_set(alias) {
        return Ok(None);
    }
    crate::local_credentials::resolve(alias).map(Some)
}

impl Resolver<'_> {
    /// Resolve `alias` (see the module docs).  The value is registered with
    /// the scrubber before it is returned.
    pub fn resolve(&self, alias: &str) -> Result<Value> {
        let (value, from_store) = self.resolve_inner(alias)?;
        // A value from the local credential store was registered by
        // [`crate::local_credentials::resolve`] with the store's policy (secret
        // keys and DSN passwords, not hosts or users); a Secret Manager value
        // is a secret through and through.
        if !from_store {
            register_secret_leaves(&value);
        }
        Ok(value)
    }

    fn resolve_inner(&self, alias: &str) -> Result<(Value, bool)> {
        if let Some(stored) = (self.local)(alias)? {
            return Ok((structured_or_string(&stored), true));
        }
        let Some(spec) = self.entries.iter().find(|e| e.name == alias) else {
            anyhow::bail!(
                "keychain alias `{alias}` is referenced but not defined: add a root `keychain:` entry named \
                 `{alias}`, or store it locally with `noetl credential set {alias}` (or {})",
                crate::local_credentials::env_var(alias)
            );
        };
        check_residency(spec)?;
        match spec.provider.as_deref().map(str::trim) {
            None => {
                let Some(reference) = spec.credential.as_deref().filter(|c| !c.trim().is_empty()) else {
                    anyhow::bail!(
                        "keychain entry `{alias}`: {}",
                        unsupported_reason(spec).unwrap_or_default()
                    );
                };
                let target = (self.render)(reference)
                    .with_context(|| format!("keychain entry `{alias}`: rendering `credential:`"))?;
                let target = target.trim();
                if target.is_empty() {
                    anyhow::bail!("keychain entry `{alias}`: `credential:` rendered empty");
                }
                match (self.local)(target)? {
                    Some(stored) => Ok((structured_or_string(&stored), true)),
                    None => anyhow::bail!(
                        "keychain entry `{alias}`: credential `{target}` is not in the local credential store; \
                         set it with `noetl credential set {target}` (or {})",
                        crate::local_credentials::env_var(target)
                    ),
                }
            }
            Some("gcp") => match &spec.map {
                Some(map) => {
                    let mut out = serde_json::Map::with_capacity(map.len());
                    for (key, template) in map {
                        let path = (self.render)(template)
                            .with_context(|| format!("keychain entry `{alias}`: rendering map key `{key}`"))?;
                        let v = self
                            .fetch_gcp(alias, path.trim())
                            .with_context(|| format!("keychain entry `{alias}`, map key `{key}`"))?;
                        out.insert(key.clone(), Value::String(v));
                    }
                    Ok((Value::Object(out), false))
                }
                None => Ok((
                    Value::String(
                        self.fetch_gcp(alias, spec.name.trim())
                            .with_context(|| format!("keychain entry `{alias}`"))?,
                    ),
                    false,
                )),
            },
            Some(_) => anyhow::bail!(
                "keychain entry `{alias}`: {}",
                unsupported_reason(spec).unwrap_or_default()
            ),
        }
    }

    fn fetch_gcp(&self, alias: &str, path: &str) -> Result<String> {
        let reference = gsm_reference(path)?;
        let value = crate::gsm_credentials::dereference_with(alias, &reference, self.fetcher)?;
        Ok(value.trim().to_string())
    }
}

/// A Secret Manager path as the server's gcp provider accepts it
/// (`projects/<p>/secrets/<s>[/versions/<v>]`, `<project>/<secret>`, or a bare
/// secret name in the project from `GOOGLE_CLOUD_PROJECT` / `GCP_PROJECT` /
/// `CLOUDSDK_CORE_PROJECT`), as a `gsm://` reference.
pub fn gsm_reference(path: &str) -> Result<String> {
    let path = path.trim();
    let path = path.strip_prefix("gsm://").unwrap_or(path).trim_end_matches('/');
    if path.is_empty() {
        anyhow::bail!("empty Secret Manager path");
    }
    let full = if let Some(rest) = path.strip_prefix("projects/") {
        if rest.ends_with("/versions") {
            anyhow::bail!("Secret Manager path ends in `/versions` with no version");
        }
        if rest.contains("/versions/") {
            format!("gsm://projects/{rest}")
        } else {
            format!("gsm://projects/{rest}/versions/latest")
        }
    } else if path.contains('/') {
        format!("gsm://{path}")
    } else {
        let project = ["GOOGLE_CLOUD_PROJECT", "GCP_PROJECT", "CLOUDSDK_CORE_PROJECT"]
            .iter()
            .find_map(|v| std::env::var(v).ok().filter(|s| !s.trim().is_empty()))
            .with_context(|| {
                format!(
                    "Secret Manager secret `{path}` has no project: use `projects/<project>/secrets/{path}` or set \
                     GOOGLE_CLOUD_PROJECT"
                )
            })?;
        format!("gsm://projects/{}/secrets/{path}/versions/latest", project.trim())
    };
    crate::gsm_credentials::parse_reference(&full)?;
    Ok(full)
}

/// The server's residency gate: with `residency: strict` and a `region`, the
/// local "server region" (`NOETL_SERVER_REGION`) must be that region or one of
/// `allowed_regions`.  `advisory` / `none` never refuse.
fn check_residency(spec: &KeychainSpec) -> Result<()> {
    if spec.residency.trim() != "strict" {
        return Ok(());
    }
    let Some(home) = spec.region.as_deref().map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(());
    };
    let here = std::env::var("NOETL_SERVER_REGION").unwrap_or_default();
    let here = here.trim();
    if here == home || spec.allowed_regions.iter().any(|r| r.trim() == here) {
        return Ok(());
    }
    anyhow::bail!(
        "keychain entry `{}`: residency is strict to region `{home}` and this runtime's region \
         (NOETL_SERVER_REGION) is `{}`",
        spec.name,
        if here.is_empty() { "<unset>" } else { here }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gsm_credentials::{GsmError, SecretRef, SecretValue};
    use std::collections::HashMap;

    fn spec(yaml: &str) -> KeychainSpec {
        let v: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
        KeychainSpec {
            name: s("name").unwrap(),
            provider: s("provider"),
            credential: s("credential"),
            map: v.get("map").map(|m| serde_yaml::from_value(m.clone()).unwrap()),
            region: s("region"),
            residency: s("residency").unwrap_or_else(|| "none".into()),
            allowed_regions: Vec::new(),
        }
    }

    fn fake(secrets: &[(&str, &str)]) -> impl Fn(&SecretRef) -> Result<SecretValue, GsmError> {
        let m: HashMap<String, String> = secrets.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |r: &SecretRef| {
            m.get(&r.canonical())
                .map(|v| SecretValue::new(v.clone()))
                .ok_or(GsmError::NotFound)
        }
    }

    fn render(t: &str) -> Result<String> {
        Ok(t.replace("{{ workload.env }}", "prod").replace("{{ env }}", "prod"))
    }

    fn no_local(_: &str) -> Result<Option<String>> {
        Ok(None)
    }

    #[test]
    fn scans_standalone_aliases() {
        let a = referenced_aliases(
            "Bearer {{ keychain.openai.api_key }} {{ mykeychain.x }} {{keychain.b}} {{ x.keychain.c }}              https://keychain.example.com/v1 echo keychain.status {% if keychain.d.e %}",
        );
        assert_eq!(a.into_iter().collect::<Vec<_>>(), vec!["b", "d", "openai"]);
    }

    /// Codex r3 P2: only what the renderer evaluates is a reference.
    #[test]
    fn evaluated_aliases_follow_the_template_syntax() {
        let cases: &[(&str, &[&str])] = &[
            // Data: raw blocks, comments, string literals, plain text.
            ("{% raw %}{{ keychain.missing.value }}{% endraw %}", &[]),
            ("{%- raw -%}{{ keychain.missing.value }}{%- endraw -%}", &[]),
            ("{%+ raw +%}{% if keychain.missing.value %}{%+ endraw +%}", &[]),
            ("{# keychain.missing.value #}", &[]),
            ("{#- {{ keychain.missing.value }} -#}", &[]),
            ("{{ 'keychain.missing.value' }}", &[]),
            (r#"{{ "keychain.missing.value" }}"#, &[]),
            (r"{{ 'it\'s keychain.missing.value' }}", &[]),
            (r#"{{ "a \" keychain.missing.value" }}"#, &[]),
            ("{{ '{{ keychain.missing.value }}' }}", &[]),
            ("{% if x == 'keychain.missing.value' %}y{% endif %}", &[]),
            ("https://keychain.example.com {{ x }} keychain.missing.value", &[]),
            // Other names.
            (
                "{{ mykeychain.x }}{{ x.keychain.c }}{{ x . keychain.c }}{{ keychain_a.b }}",
                &[],
            ),
            ("{% for keychain in rows %}{{ keychain.name }}{% endfor %}", &[]),
            // References.
            (
                "{{ keychain.a.value }}{{keychain.b}}{{- keychain.c -}}",
                &["a", "b", "c"],
            ),
            ("{{ keychain.a-}}", &["a"]),
            // `-` is a minus in the dot form; a subscript takes any alias.
            ("{{ keychain.my-alias.value }}", &["my"]),
            ("{{ keychain.a-b.value }}", &["a"]),
            ("{{ keychain.a - b.value }}", &["a"]),
            ("{{ keychain.a-keychain.b.value }}", &["a", "b"]),
            ("{{ keychain['a-b'].value }}", &["a-b"]),
            (
                r#"{{ keychain['a'].v ~ keychain["b"]['v'] ~ keychain [ 'c' ] }}"#,
                &["a", "b", "c"],
            ),
            (
                "{{ keychain[name] }}{{ keychain['a' ~ x] }}{{ keychain['' ] }}{{ keychain['",
                &[],
            ),
            (
                "{{ keychain.a.value | default('keychain.missing.value') | upper }}",
                &["a"],
            ),
            (
                "{{ 'keychain.missing.value ' ~ keychain.real.value ~ \"'\" }}",
                &["real"],
            ),
            (r"{{ 'it\'s ' ~ keychain.real.value }}", &["real"]),
            ("{{ '}}' ~ keychain.real.value }}", &["real"]),
            ("{% if keychain.a.v %}{% elif keychain.b.v %}{% endif %}", &["a", "b"]),
            (
                "{% set t = keychain.a.v %}{% for r in keychain.b %}{% endfor %}",
                &["a", "b"],
            ),
            (
                "{% raw %}{{ keychain.missing.v }}{% endraw %}{# keychain.x.v #}{{ keychain.real.v }}",
                &["real"],
            ),
        ];
        for (template, want) in cases {
            let got = evaluated_aliases(template);
            assert_eq!(got.iter().map(String::as_str).collect::<Vec<_>>(), *want, "{template}");
        }
    }

    #[test]
    fn gcp_map_entry_assembles_object() {
        let _l = crate::secret_scrubber::test_lock();
        let entries = vec![spec(
            "name: api\nprovider: gcp\nmap:\n  key: 'projects/p/secrets/k-{{ workload.env }}'\n  other: 'p/o'\n",
        )];
        let f = fake(&[
            ("projects/p/secrets/k-prod/versions/latest", "sk-1 "),
            ("projects/p/secrets/o/versions/latest", "o-2"),
        ]);
        let r = Resolver {
            entries: &entries,
            render: &render,
            fetcher: &f,
            local: &no_local,
        };
        assert_eq!(
            r.resolve("api").unwrap(),
            serde_json::json!({"key": "sk-1", "other": "o-2"})
        );
    }

    #[test]
    fn gcp_single_entry_is_a_string_and_missing_secret_errors() {
        let _l = crate::secret_scrubber::test_lock();
        let entries = vec![
            spec("name: projects/p/secrets/tok\nprovider: gcp\n"),
            spec("name: gone\nprovider: gcp\nmap: {k: projects/p/secrets/nope}\n"),
        ];
        let f = fake(&[("projects/p/secrets/tok/versions/latest", "t-1")]);
        let r = Resolver {
            entries: &entries,
            render: &render,
            fetcher: &f,
            local: &no_local,
        };
        assert_eq!(r.resolve("projects/p/secrets/tok").unwrap(), serde_json::json!("t-1"));
        let e = format!("{:#}", r.resolve("gone").unwrap_err());
        assert!(e.contains("gone") && e.contains("`k`"), "{e}");
    }

    #[test]
    fn credential_indirection_and_local_store_win() {
        let _l = crate::secret_scrubber::test_lock();
        let entries = vec![
            spec("name: db\ncredential: 'pg_{{ env }}'\n"),
            spec("name: api\nprovider: gcp\n"),
        ];
        let local = |a: &str| -> Result<Option<String>> {
            Ok(match a {
                "pg_prod" => Some(r#"{"type":"postgres","data":{"db_password":"pw-1"}}"#.to_string()),
                "api" => Some("local-token".to_string()),
                _ => None,
            })
        };
        let f = fake(&[]);
        let r = Resolver {
            entries: &entries,
            render: &render,
            fetcher: &f,
            local: &local,
        };
        assert_eq!(r.resolve("db").unwrap(), serde_json::json!({"db_password": "pw-1"}));
        // A stored credential named like the alias wins, as on the server.
        assert_eq!(r.resolve("api").unwrap(), serde_json::json!("local-token"));
    }

    #[test]
    fn unsupported_and_undefined_are_clear_errors() {
        let _l = crate::secret_scrubber::test_lock();
        let entries = vec![spec("name: a\nprovider: aws\n"), spec("name: o\nkind: oauth2\n")];
        let f = fake(&[]);
        let r = Resolver {
            entries: &entries,
            render: &render,
            fetcher: &f,
            local: &no_local,
        };
        assert!(format!("{:#}", r.resolve("a").unwrap_err()).contains("provider: aws"));
        assert!(format!("{:#}", r.resolve("o").unwrap_err()).contains("neither"));
        let e = format!("{:#}", r.resolve("nope").unwrap_err());
        assert!(e.contains("not defined") && e.contains("NOETL_CREDENTIAL_NOPE"), "{e}");
        assert!(unsupported_reason(&entries[0]).is_some());
        assert!(unsupported_reason(&spec("name: g\nprovider: gcp\n")).is_none());
    }

    #[test]
    fn strict_residency_refuses_before_fetch() {
        let _l = crate::secret_scrubber::test_lock();
        let entries = vec![spec(
            "name: eu\nprovider: gcp\nregion: kc-test-nowhere-1\nresidency: strict\nmap: {k: projects/p/secrets/s}\n",
        )];
        let f = |_: &SecretRef| -> Result<SecretValue, GsmError> { panic!("fetched despite residency") };
        let r = Resolver {
            entries: &entries,
            render: &render,
            fetcher: &f,
            local: &no_local,
        };
        assert!(format!("{:#}", r.resolve("eu").unwrap_err()).contains("residency"));
    }

    #[test]
    fn resolved_values_are_scrubbed() {
        let _l = crate::secret_scrubber::test_lock();
        let _g = crate::secret_scrubber::begin_run();
        let entries = vec![spec("name: api\nprovider: gcp\nmap: {key: projects/p/secrets/s2}\n")];
        let f = fake(&[("projects/p/secrets/s2/versions/latest", "very-secret-value")]);
        let r = Resolver {
            entries: &entries,
            render: &render,
            fetcher: &f,
            local: &no_local,
        };
        r.resolve("api").unwrap();
        let out = crate::secret_scrubber::scrub_str("echo very-secret-value").into_owned();
        assert!(!out.contains("very-secret-value"), "{out}");
    }

    #[test]
    fn structured_or_string_matches_server() {
        assert_eq!(structured_or_string("plain"), serde_json::json!("plain"));
        assert_eq!(
            structured_or_string(r#"{"data":{"a":"1"}}"#),
            serde_json::json!({"a":"1"})
        );
        assert_eq!(structured_or_string("{bad"), serde_json::json!("{bad"));
        assert_eq!(
            structured_or_string(r#"{"data":"x","k":"v"}"#),
            serde_json::json!({"k":"v"})
        );
    }

    #[test]
    fn gsm_reference_forms() {
        assert_eq!(
            gsm_reference("projects/p/secrets/s").unwrap(),
            "gsm://projects/p/secrets/s/versions/latest"
        );
        assert_eq!(
            gsm_reference("projects/p/secrets/s/versions/3").unwrap(),
            "gsm://projects/p/secrets/s/versions/3"
        );
        assert!(gsm_reference("projects/p/secrets/s/versions/").is_err());
        assert_eq!(
            gsm_reference("projects/p/secrets/s/").unwrap(),
            "gsm://projects/p/secrets/s/versions/latest"
        );
        assert!(gsm_reference("projects/p/../x").is_err());
    }
}
