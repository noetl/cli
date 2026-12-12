//! Root `keychain:` on the local runtime (`noetl_executor::keychain`): an alias a
//! step references is resolved, bound as `keychain.<alias>[.<field>]`, sent to
//! the tool, and scrubbed from everything the run prints or persists.

use std::path::{Path, PathBuf};
use std::process::Command;

use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "kc-secret-token-9f3a71";

fn noetl_bin(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_noetl"));
    cmd.args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env("NOETL_CREDENTIALS_DIR", dir.join("creds"))
        .env_remove("NOETL_LOCAL_STRICT")
        .env_remove("RUST_LOG");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("noetl binary runs")
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("noetl-kc-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn all_bytes(dir: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(all_bytes(&p));
            } else if let Ok(b) = std::fs::read(&p) {
                out.extend(b);
            }
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// A `credential:` entry (rendered against the workload) feeds an http header
/// and a shell step; the request carries the token, the output never does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keychain_credential_entry_resolves_into_http_and_is_scrubbed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/data"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"echo": TOKEN, "ok": true})))
        .mount(&server)
        .await;
    let dir = scratch("http");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        format!(
            r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: kc_http }}
workload: {{ env: prod }}
keychain:
  - name: api
    credential: "api_{{{{ workload.env }}}}"
workflow:
  - step: start
    next: [ {{ step: call }} ]
  - step: call
    tool:
      kind: http
      method: GET
      url: "{}/data"
      headers:
        Authorization: "Bearer {{{{ keychain.api.token }}}}"
    next: [ {{ step: show }} ]
  - step: show
    tool: {{ kind: shell, cmds: [ 'echo "tok={{{{ keychain.api.token }}}}"' ] }}
"#,
            server.uri()
        ),
    )
    .unwrap();
    let cred = format!(r#"{{"type":"bearer","data":{{"token":"{TOKEN}"}}}}"#);
    let out = noetl_bin(
        &dir,
        &["run", "-r", "local", "--json", "--verbose", file.to_str().unwrap()],
        &[("NOETL_CREDENTIAL_API_PROD", cred.as_str())],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1, "the header matcher must match the resolved token");
    assert!(stdout.contains("tok=[REDACTED]"), "{stdout}");
    assert!(
        !stdout.contains(TOKEN) && !stderr.contains(TOKEN),
        "leaked:\n{stdout}\n{stderr}"
    );
    assert!(!stderr.contains("not implemented by the local runtime"), "{stderr}");
    assert!(
        !contains(&all_bytes(&dir.join("local")), TOKEN),
        "token persisted under NOETL_LOCAL_DIR"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A stored credential named like the alias resolves with no `keychain:` entry
/// (the server's stored-credential lookup comes first), as a plain string.
#[test]
fn stored_credential_resolves_bare_alias() {
    let dir = scratch("bare");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: kc_bare }
workflow:
  - step: start
    tool: { kind: shell, cmds: [ 'test "{{ keychain.plain }}" = "plain-value-1234" && echo same' ] }
"#,
    )
    .unwrap();
    let out = noetl_bin(
        &dir,
        &["run", "-r", "local", "--json", file.to_str().unwrap()],
        &[("NOETL_CREDENTIAL_PLAIN", "plain-value-1234")],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("same"), "{stdout}");
    std::fs::remove_dir_all(&dir).ok();
}

/// An alias found nowhere fails the step, naming the alias and where to set it;
/// the step's tool never runs with the literal template.
#[test]
fn undefined_alias_fails_the_step() {
    let dir = scratch("undef");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: kc_undef }
workflow:
  - step: start
    tool: { kind: shell, cmds: [ 'echo "{{ keychain.missing.token }}" > RAN' ] }
"#,
    )
    .unwrap();
    let out = noetl_bin(&dir, &["run", "-r", "local", file.to_str().unwrap()], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("keychain alias \u{60}missing\u{60}"), "{stderr}");
    assert!(stderr.contains("NOETL_CREDENTIAL_MISSING"), "{stderr}");
    assert!(!dir.join("RAN").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// A provider the local runtime cannot reach is one `local_runtime` finding
/// (refused under `--strict`); without `--strict` the run proceeds and only a
/// step referencing it fails.
#[test]
fn unsupported_provider_is_a_finding_strict_refuses() {
    let dir = scratch("aws");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: kc_aws }
keychain:
  - name: awsy
    provider: aws
    map: { key: "prod/api" }
workflow:
  - step: start
    tool: { kind: shell, cmds: [ 'touch RAN' ] }
"#,
    )
    .unwrap();
    let out = noetl_bin(&dir, &["run", "-r", "local", file.to_str().unwrap()], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        stderr.matches("\u{60}provider: aws\u{60} is not available").count(),
        1,
        "{stderr}"
    );
    assert!(dir.join("RAN").exists());
    std::fs::remove_file(dir.join("RAN")).unwrap();
    let out = noetl_bin(&dir, &["run", "-r", "local", "--strict", file.to_str().unwrap()], &[]);
    assert!(!out.status.success());
    assert!(!dir.join("RAN").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// A `provider: gcp` map entry reads Secret Manager through ADC; with no ADC
/// on the test machine it fails clearly, naming the entry and key, never a value.
#[test]
fn gcp_entry_without_adc_fails_clearly() {
    let dir = scratch("gcp");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: kc_gcp }
keychain:
  - name: openai
    provider: gcp
    map: { api_key: "projects/no-such-project-kc/secrets/openai" }
workflow:
  - step: start
    tool: { kind: shell, cmds: [ 'echo "{{ keychain.openai.api_key }}"' ] }
"#,
    )
    .unwrap();
    let out = noetl_bin(
        &dir,
        &["run", "-r", "local", file.to_str().unwrap()],
        &[
            (
                "GOOGLE_APPLICATION_CREDENTIALS",
                dir.join("none.json").to_str().unwrap(),
            ),
            ("CLOUDSDK_CONFIG", dir.join("gcloud").to_str().unwrap()),
            ("GCE_METADATA_HOST", "127.0.0.1:9"),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("keychain entry \u{60}openai\u{60}"), "{stderr}");
    std::fs::remove_dir_all(&dir).ok();
}

/// A stored credential keeps the store's scrubbing policy (its host is not
/// redacted, its password is); text such as `keychain.example.com` outside a
/// template is not a reference; a `when:` guard may reference an alias.
#[test]
fn store_policy_plain_text_and_guards() {
    let dir = scratch("policy");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: kc_policy }
keychain:
  - name: db
    credential: pg_local
workflow:
  - step: start
    next: [ { step: show } ]
  - step: show
    when: "{{ keychain.db.db_host == 'db.internal.example' }}"
    tool: { kind: shell, cmds: [ 'echo "host={{ keychain.db.db_host }} pw={{ keychain.db.db_password }} see https://keychain.example.com"' ] }
"#,
    )
    .unwrap();
    let out = noetl_bin(
        &dir,
        &["run", "-r", "local", "--json", file.to_str().unwrap()],
        &[(
            "NOETL_CREDENTIAL_PG_LOCAL",
            r#"{"type":"postgres","data":{"db_host":"db.internal.example","db_password":"pg-pass-77aa31"}}"#,
        )],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("host=db.internal.example"), "{stdout}");
    assert!(
        stdout.contains("pw=[REDACTED]") && !stdout.contains("pg-pass-77aa31"),
        "{stdout}"
    );
    assert!(stdout.contains("https://keychain.example.com"), "{stdout}");
    std::fs::remove_dir_all(&dir).ok();
}

/// noetl/cli#186: `auth: {type: bearer, credential: <alias>}` on `kind: http`
/// falls back to the root `keychain:` entry named `<alias>` (its `credential:`
/// rendered against the workload) when the alias is not in the local store;
/// a credential stored under the alias itself still wins.  The token reaches
/// the server and never the output.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_bearer_alias_falls_back_to_keychain_entry_and_local_store_wins() {
    const KC_TOKEN: &str = "kc-auth-fallback-tok-4d91";
    const LOCAL_TOKEN: &str = "local-store-wins-tok-5521";
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;
    let dir = scratch("authfb");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        format!(
            r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: kc_auth_fallback }}
workload: {{ env: prod }}
keychain:
  - name: api_auth
    credential: "tok_{{{{ workload.env }}}}"
workflow:
  - step: start
    tool:
      kind: http
      method: GET
      url: "{}/data"
      auth: {{ type: bearer, credential: api_auth }}
"#,
            server.uri()
        ),
    )
    .unwrap();
    let last_auth = |reqs: &[wiremock::Request]| -> String {
        let r = reqs.last().expect("a request reached the server");
        r.headers.get("authorization").unwrap().to_str().unwrap().to_string()
    };

    // Not in the local store: the keychain entry resolves it (via tok_prod).
    let out = noetl_bin(
        &dir,
        &["run", "-r", "local", "--json", "--verbose", file.to_str().unwrap()],
        &[("NOETL_CREDENTIAL_TOK_PROD", KC_TOKEN)],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(last_auth(&reqs), format!("Bearer {KC_TOKEN}"));
    assert!(
        !stdout.contains(KC_TOKEN) && !stderr.contains(KC_TOKEN),
        "leaked:\n{stdout}\n{stderr}"
    );

    // A credential stored under the alias itself wins over the entry.
    let out = noetl_bin(
        &dir,
        &["run", "-r", "local", "--json", file.to_str().unwrap()],
        &[
            ("NOETL_CREDENTIAL_TOK_PROD", KC_TOKEN),
            ("NOETL_CREDENTIAL_API_AUTH", LOCAL_TOKEN),
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let reqs = server.received_requests().await.unwrap();
    assert_eq!(last_auth(&reqs), format!("Bearer {LOCAL_TOKEN}"));
    std::fs::remove_dir_all(&dir).ok();
}

/// noetl/cli#186: `auth: tenant_db` on `kind: postgres` resolves through the
/// entry `credential: "pg_{{ workload.tenant_code }}"` (no database here: the
/// DSN points at a closed port, so the step gets as far as connecting, which
/// it only does once the alias resolved).  An alias in neither the store nor
/// the keychain fails naming both.
#[test]
fn postgres_auth_alias_resolves_through_per_tenant_keychain_entry() {
    const PG_PASSWORD: &str = "pg-tenant-pass-8a3f";
    let dir = scratch("pgtenant");
    let file = dir.join("p.yaml");
    let playbook = |alias: &str| {
        format!(
            r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: kc_pg_tenant }}
workload: {{ tenant_code: acme }}
keychain:
  - name: tenant_db
    credential: "pg_{{{{ workload.tenant_code }}}}"
workflow:
  - step: start
    tool:
      kind: postgres
      auth: {alias}
      command: SELECT 1
"#
        )
    };
    let dsn = format!("postgresql://app:{PG_PASSWORD}@127.0.0.1:1/acme");
    let env = [("NOETL_CREDENTIAL_PG_ACME", dsn.as_str())];

    std::fs::write(&file, playbook("tenant_db")).unwrap();
    let out = noetl_bin(&dir, &["run", "-r", "local", file.to_str().unwrap()], &env);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "nothing listens on port 1:\n{stderr}");
    assert!(
        !stderr.contains("is not set or empty") && !stderr.contains("no root"),
        "the alias did not resolve:\n{stderr}"
    );
    assert!(stderr.contains("postgres"), "{stderr}");
    assert!(!stderr.contains(PG_PASSWORD), "password leaked:\n{stderr}");

    std::fs::write(&file, playbook("nowhere_db")).unwrap();
    let out = noetl_bin(&dir, &["run", "-r", "local", file.to_str().unwrap()], &env);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("NOETL_CREDENTIAL_NOWHERE_DB"), "{stderr}");
    assert!(
        stderr.contains("no root \u{60}keychain:\u{60} entry named \u{60}nowhere_db\u{60}"),
        "{stderr}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// A credential stored under an unsupported entry's name wins, so `--strict`
/// accepts the playbook and the step sees the stored value.
#[test]
fn stored_credential_overrides_unsupported_provider_under_strict() {
    let dir = scratch("override");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: kc_override }
keychain:
  - name: vaulty
    provider: vault
workflow:
  - step: start
    tool: { kind: shell, cmds: [ 'test "{{ keychain.vaulty }}" = "vault-local-99812" && echo matched' ] }
"#,
    )
    .unwrap();
    let out = noetl_bin(
        &dir,
        &["run", "-r", "local", "--strict", "--json", file.to_str().unwrap()],
        &[("NOETL_CREDENTIAL_VAULTY", "vault-local-99812")],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("matched"), "{stdout}");
    std::fs::remove_dir_all(&dir).ok();
}
