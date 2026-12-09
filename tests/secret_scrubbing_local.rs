//! Secret VALUE scrubbing on the local runtime (`noetl_executor::secret_scrubber`).
//!
//! An endpoint that echoes its bearer token under an unrelated key, or as a
//! bare scalar body, must not get that token into anything the runtime
//! persists or prints: the `RunOutcome`, the `--json` envelope, the verbose
//! progress lines.  Data handed from one step to the next stays intact.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use noetl::PlaybookRunner;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const MARKER: &str = "[REDACTED]";

/// Echo the request's bearer token back: as `{"echo": <token>, "n": 1}`, or
/// as the whole (scalar) body.
struct EchoToken {
    scalar: bool,
}

impl wiremock::Respond for EchoToken {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let token = req
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim_start_matches("Bearer ")
            .to_string();
        if self.scalar {
            ResponseTemplate::new(200).set_body_string(token)
        } else {
            ResponseTemplate::new(200).set_body_json(json!({"echo": token, "n": 1}))
        }
    }
}

async fn echo_server() -> MockServer {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/echo"))
        .respond_with(EchoToken { scalar: false })
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/scalar"))
        .respond_with(EchoToken { scalar: true })
        .mount(&s)
        .await;
    s
}

/// Calls both echo routes with the bearer credential `alias`, then checks in
/// a later step that the in-memory value is still the real token.
fn echo_playbook(name: &str, alias: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("noetl-scrub-{}-{}", name, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        format!(
            r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: {name} }}
workload: {{ base: "" }}
workflow:
  - step: start
    next: [ {{ step: call }} ]
  - step: call
    tool:
      kind: http
      method: GET
      url: "{{{{ workload.base }}}}/echo"
      auth: {{ type: bearer, credential: {alias} }}
    next: [ {{ step: scalar }} ]
  - step: scalar
    tool:
      kind: http
      method: GET
      url: "{{{{ workload.base }}}}/scalar"
      auth: {{ type: bearer, credential: {alias} }}
    next: [ {{ step: same }} ]
  - step: same
    tool: {{ kind: shell, cmds: [ 'test "{{{{ call.body.echo }}}}" = "$SCRUB_EXPECT" && echo same-value' ] }}
"#
        ),
    )
    .unwrap();
    (dir, file)
}

fn assert_clean(what: &str, text: &str, token: &str) {
    assert!(!text.contains(token), "{what} leaks the token: {text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_echoed_bearer_token_is_scrubbed_from_the_outcome() {
    const TOKEN: &str = "echo-bearer-token-5a1f9e";
    let server = echo_server().await;
    std::env::set_var("NOETL_CREDENTIAL_SCRUB_ECHO_LIB", TOKEN);
    std::env::set_var("SCRUB_EXPECT", TOKEN);
    let (dir, file) = echo_playbook("scrub_echo_lib", "scrub_echo_lib");
    let vars: HashMap<String, String> = [("base".to_string(), server.uri())].into_iter().collect();
    let out = PlaybookRunner::new(file)
        .with_variables(vars)
        .with_quiet(true)
        .run()
        .expect("playbook runs");
    assert_eq!(out.status, "ok", "{:?}", out.error);

    // The next step saw the real value (in-memory data is not scrubbed).
    assert_eq!(out.step_results["same"], "same-value");

    // Both echoes are scrubbed in the recorded results, whatever the key.
    let call: serde_json::Value = serde_json::from_str(&out.step_results["call"]).unwrap();
    assert_eq!(call["body"]["echo"], MARKER, "{call}");
    assert_eq!(call["body"]["n"], 1, "{call}");
    assert!(
        out.step_results["scalar"].contains(MARKER),
        "{}",
        out.step_results["scalar"]
    );
    let serialized = serde_json::to_string(&out).unwrap();
    assert_clean("RunOutcome", &serialized, TOKEN);
    assert_clean("final result", out.final_result.as_deref().unwrap_or(""), TOKEN);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_binary_never_prints_the_echoed_token() {
    const TOKEN: &str = "echo-bearer-token-bin-77c3";
    let server = echo_server().await;
    let (dir, file) = echo_playbook("scrub_echo_bin", "scrub_echo_bin");
    let run = |extra: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_noetl"))
            .args(["run", "-r", "local"])
            .args(extra)
            .arg(&file)
            .args(["--set", &format!("base={}", server.uri())])
            .env("HOME", &dir)
            .env("NOETL_LOCAL_DIR", dir.join("local"))
            .env("NOETL_CREDENTIAL_SCRUB_ECHO_BIN", TOKEN)
            .env("SCRUB_EXPECT", TOKEN)
            .env_remove("NOETL_LOCAL_STRICT")
            .output()
            .expect("noetl binary runs")
    };
    // Verbose: progress lines (the response previews) on stderr.
    let verbose = run(&["--verbose"]);
    let stderr = String::from_utf8_lossy(&verbose.stderr);
    assert!(verbose.status.success(), "{stderr}");
    assert!(
        stderr.contains(MARKER),
        "the response preview is printed, scrubbed: {stderr}"
    );
    assert_clean("verbose stderr", &stderr, TOKEN);
    assert_clean("verbose stdout", &String::from_utf8_lossy(&verbose.stdout), TOKEN);

    // --json: the envelope on stdout.
    let json_run = run(&["--json"]);
    let stdout = String::from_utf8_lossy(&json_run.stdout);
    assert!(
        json_run.status.success(),
        "{}",
        String::from_utf8_lossy(&json_run.stderr)
    );
    let envelope: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON envelope");
    assert_eq!(envelope["step_results"]["same"], "same-value");
    assert!(stdout.contains(MARKER), "{stdout}");
    assert_clean("--json stdout", &stdout, TOKEN);
    assert_clean("--json stderr", &String::from_utf8_lossy(&json_run.stderr), TOKEN);
    std::fs::remove_dir_all(&dir).ok();
}

/// A `gsm://` value (served from the in-memory Secret Manager cache, so no
/// network) that ends up in an error message is scrubbed from the error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gsm_value_in_an_error_is_scrubbed() {
    const VALUE: &str = "gsm-payload-err-0d9e44";
    noetl_executor::gsm_credentials::seed_cache_for_tests("gsm://scrub-proj/err_token", VALUE).unwrap();
    std::env::set_var("NOETL_CREDENTIAL_SCRUB_GSM_ERR", "gsm://scrub-proj/err_token");
    let server = echo_server().await;
    let dir = std::env::temp_dir().join(format!("noetl-scrub-gsm-err-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: scrub_gsm_err }
workload: { base: "" }
workflow:
  - step: start
    next: [ { step: call } ]
  - step: call
    tool:
      kind: http
      method: GET
      url: "{{ workload.base }}/scalar"
      auth: { type: bearer, credential: scrub_gsm_err }
    next: [ { step: boom } ]
  - step: boom
    tool: { kind: rhai, code: 'throw "upstream rejected {{ call.body }}"' }
"#,
    )
    .unwrap();
    let vars: HashMap<String, String> = [("base".to_string(), server.uri())].into_iter().collect();
    let err = PlaybookRunner::new(file)
        .with_variables(vars)
        .with_quiet(true)
        .run()
        .expect_err("the rhai step throws");
    for text in [format!("{err}"), format!("{err:#}"), format!("{err:?}")] {
        assert_clean("run error", &text, VALUE);
    }
    assert!(format!("{err:#}").contains(MARKER), "{err:#}");
    std::fs::remove_dir_all(&dir).ok();
}

/// With no secret in the output, scrubbing changes nothing (byte-identical
/// results), even while an unrelated secret is registered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_without_secrets_is_unchanged() {
    let dir = std::env::temp_dir().join(format!("noetl-scrub-clean-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: scrub_clean }
workflow:
  - step: start
    next: [ { step: say } ]
  - step: say
    tool: { kind: shell, cmds: [ "printf '{\"rows\": 3, \"note\": \"a b\\\\tc\"}'" ] }
"#,
    )
    .unwrap();
    let run = |p: &Path| {
        let out = PlaybookRunner::new(p.to_path_buf()).with_quiet(true).run().unwrap();
        (out.step_results, out.final_result)
    };
    let plain = run(&file);
    let scoped = {
        let _g = noetl_executor::secret_scrubber::begin_run();
        noetl_executor::secret_scrubber::register("unrelated-secret-value");
        run(&file)
    };
    assert_eq!(plain, scoped);
    assert!(plain.0["say"].contains("\"rows\": 3"), "{:?}", plain.0);
    std::fs::remove_dir_all(&dir).ok();
}
