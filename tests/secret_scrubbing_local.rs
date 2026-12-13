//! Secret VALUE scrubbing on the local runtime (`noetl_executor::secret_scrubber`).
//!
//! An endpoint that echoes its bearer token under an unrelated key, or as a
//! bare scalar body, must not get that token into anything the runtime
//! persists or prints: the `RunOutcome`, the `--json` envelope, the verbose
//! progress lines, sinks, the `--event-buffer` files, the top-level `Error:`
//! line.  Data handed from one step to the next stays intact.
//!
//! In-process tests that set environment variables or open a scrubbing scope
//! hold [`EnvScope`] (the shared scrubber test lock) and restore the
//! environment; binary-level tests pass their environment to the subprocess.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use noetl::PlaybookRunner;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const MARKER: &str = "[REDACTED]";

/// Sets environment variables for one in-process test, serialized with every
/// other test here that touches the environment or the scrubber registry;
/// restores them on drop.
struct EnvScope {
    saved: Vec<(String, Option<std::ffi::OsString>)>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl EnvScope {
    fn set(vars: &[(&str, &str)]) -> Self {
        let lock = noetl_executor::secret_scrubber::test_lock();
        let saved = vars
            .iter()
            .map(|(k, v)| {
                let old = std::env::var_os(k);
                std::env::set_var(k, v);
                (k.to_string(), old)
            })
            .collect();
        Self { saved, _lock: lock }
    }
}

impl Drop for EnvScope {
    fn drop(&mut self) {
        for (k, old) in self.saved.drain(..) {
            match old {
                Some(v) => std::env::set_var(&k, v),
                None => std::env::remove_var(&k),
            }
        }
    }
}

/// Run the `noetl` binary in `dir` (its own HOME / local dir) with `env`.
fn noetl_bin(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_noetl"));
    cmd.args(args)
        .env("HOME", dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env_remove("NOETL_LOCAL_STRICT")
        .env_remove("RUST_LOG");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("noetl binary runs")
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("noetl-scrub-{}-{}", name, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Every byte of every file under `dir`.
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

fn bytes_contain(haystack: &[u8], needle: &str) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle.as_bytes())
}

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

/// A shell step's stored result (the worker's `{exit_code, stdout, stderr}`
/// JSON text, noetl/cli#133), parsed.
fn shell_result(text: &str) -> serde_json::Value {
    let value: serde_json::Value = serde_json::from_str(text).expect("a JSON shell result");
    assert_eq!(value["exit_code"], 0, "{value}");
    value
}

/// The `same` step of the echo playbooks printed `same-value`: the next step
/// saw the real token (in-memory data is not scrubbed).
fn assert_same_value(result: &serde_json::Value) {
    let text = result.as_str().unwrap_or_else(|| panic!("no stored result: {result}"));
    assert_eq!(shell_result(text)["stdout"], "same-value\n", "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_echoed_bearer_token_is_scrubbed_from_the_outcome() {
    const TOKEN: &str = "echo-bearer-token-5a1f9e";
    // A `gsm://` reference (seeded cache): the run-start environment pass
    // skips references, so the registration done when the alias resolves is
    // what scrubs the echo.
    let _env = EnvScope::set(&[
        ("NOETL_CREDENTIAL_SCRUB_ECHO_LIB", "gsm://scrub-proj/echo_lib_token"),
        ("SCRUB_EXPECT", TOKEN),
    ]);
    noetl_executor::gsm_credentials::seed_cache_for_tests("gsm://scrub-proj/echo_lib_token", TOKEN).unwrap();
    let server = echo_server().await;
    let (dir, file) = echo_playbook("scrub_echo_lib", "scrub_echo_lib");
    let vars: HashMap<String, String> = [("base".to_string(), server.uri())].into_iter().collect();
    let out = PlaybookRunner::new(file)
        .with_variables(vars)
        .with_quiet(true)
        .run()
        .expect("playbook runs");
    assert_eq!(out.status, "ok", "{:?}", out.error);

    // The next step saw the real value (in-memory data is not scrubbed).
    assert_same_value(&json!(out.step_results["same"]));

    // Both echoes are scrubbed in the recorded results, whatever the key.
    let call: serde_json::Value = serde_json::from_str(&out.step_results["call"]).unwrap();
    assert_eq!(call["status_code"], 200, "{call}");
    assert_eq!(call["data"]["echo"], MARKER, "{call}");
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

/// The credential lives in the 0600 credentials file (no `NOETL_CREDENTIAL_*`
/// variable reaches the subprocess), so the registration done when the alias
/// resolves is what keeps the token out.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_binary_never_prints_the_echoed_token() {
    use std::os::unix::fs::PermissionsExt;
    const TOKEN: &str = "echo-bearer-token-bin-77c3";
    const ALIAS: &str = "scrub_echo_bin";
    let server = echo_server().await;
    let (dir, file) = echo_playbook("scrub_echo_bin", ALIAS);
    let store = dir.join("creds");
    std::fs::create_dir_all(&store).unwrap();
    let cred = store.join(ALIAS);
    std::fs::write(&cred, format!("{TOKEN}\n")).unwrap();
    std::fs::set_permissions(&cred, std::fs::Permissions::from_mode(0o600)).unwrap();
    let run = |extra: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_noetl"));
        cmd.args(["run", "-r", "local"])
            .args(extra)
            .arg(&file)
            .args(["--set", &format!("base={}", server.uri())])
            .env("HOME", &dir)
            .env("NOETL_LOCAL_DIR", dir.join("local"))
            .env("NOETL_CREDENTIALS_DIR", &store)
            .env("SCRUB_EXPECT", TOKEN)
            .env_remove("NOETL_LOCAL_STRICT");
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("NOETL_CREDENTIAL_") {
                cmd.env_remove(&k);
            }
        }
        cmd.output().expect("noetl binary runs")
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
    assert_same_value(&envelope["step_results"]["same"]);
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
    let _env = EnvScope::set(&[("NOETL_CREDENTIAL_SCRUB_GSM_ERR", "gsm://scrub-proj/err_token")]);
    noetl_executor::gsm_credentials::seed_cache_for_tests("gsm://scrub-proj/err_token", VALUE).unwrap();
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
    let _env = EnvScope::set(&[]);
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
    let say = shell_result(&plain.0["say"]);
    let stdout = say["stdout"].as_str().unwrap_or_default();
    assert!(stdout.contains("\"rows\": 3"), "{say}");
    std::fs::remove_dir_all(&dir).ok();
}

/// `--verbose` prints a response preview cut at 200 characters.  The cut is
/// made AFTER scrubbing, on a char boundary: a token straddling the cut, after
/// multi-byte text, leaves no prefix behind (and no panic).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_verbose_preview_never_shows_a_token_prefix() {
    const TOKEN: &str = "PFXLEAK-verbose-token-0a9b8c7d";
    struct Padded;
    impl wiremock::Respond for Padded {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let pad: usize = req.url.path().rsplit('/').next().unwrap().parse().unwrap();
            let token = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .trim_start_matches("Bearer ")
                .to_string();
            ResponseTemplate::new(200).set_body_string(format!("{}{token}{}", "é".repeat(pad), "ü".repeat(300)))
        }
    }
    let server = MockServer::start().await;
    Mock::given(method("GET")).respond_with(Padded).mount(&server).await;
    let dir = scratch("verbose-prefix");
    // The token's start sweeps across the 200-character cut, wherever the
    // body sits in the result.
    let pads: Vec<usize> = (100..=200).step_by(4).collect();
    let mut yaml = String::from(
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: { name: verbose_prefix }\nworkload: { base: \"\" }\nworkflow:\n  - step: start\n    next: [ { step: p100 } ]\n",
    );
    for (i, pad) in pads.iter().enumerate() {
        yaml.push_str(&format!(
            "  - step: p{pad}\n    tool:\n      kind: http\n      method: GET\n      url: \"{{{{ workload.base }}}}/pad/{pad}\"\n      auth: {{ type: bearer, credential: verbose_prefix }}\n"
        ));
        if let Some(next) = pads.get(i + 1) {
            yaml.push_str(&format!("    next: [ {{ step: p{next} }} ]\n"));
        }
    }
    let file = dir.join("p.yaml");
    std::fs::write(&file, yaml).unwrap();
    let out = noetl_bin(
        &dir,
        &[
            "run",
            "-r",
            "local",
            "--verbose",
            file.to_str().unwrap(),
            "--set",
            &format!("base={}", server.uri()),
        ],
        &[("NOETL_CREDENTIAL_VERBOSE_PREFIX", TOKEN)],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("Response: "), "{stderr}");
    assert!(stderr.contains("é"), "non-ASCII text is printed: {stderr}");
    // The sweep put the token inside some previews (scrubbed) and across the
    // cut in others.
    let previews: Vec<&str> = stderr.lines().filter(|l| l.contains("Response: ")).collect();
    assert_eq!(previews.len(), pads.len(), "{stderr}");
    assert!(previews.iter().any(|l| l.contains("[REDACTED]")), "{stderr}");
    assert!(previews.iter().any(|l| !l.contains("[REDACTED]")), "{stderr}");
    assert!(!stderr.contains("PFXLEAK"), "a token prefix leaked: {stderr}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("PFXLEAK"));
    std::fs::remove_dir_all(&dir).ok();
}

/// A registered value that is a common word (`postgres`) scrubs result values
/// but never renames a step: `step_results` stays keyed by the real names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_names_are_never_scrubbed() {
    let _env = EnvScope::set(&[("NOETL_CREDENTIAL_SCRUB_STEP_NAMES", "postgres")]);
    let dir = scratch("step-names");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: step_names }
workflow:
  - step: start
    next: [ { step: postgres_version } ]
  - step: postgres_version
    tool: { kind: shell, cmds: [ "echo postgres 16" ] }
"#,
    )
    .unwrap();
    let out = PlaybookRunner::new(file).with_quiet(true).run().unwrap();
    assert_eq!(out.status, "ok", "{:?}", out.error);
    assert!(
        out.executed_steps.iter().any(|s| s == "postgres_version"),
        "{:?}",
        out.executed_steps
    );
    let value = out
        .step_results
        .get("postgres_version")
        .expect("looked up by its real name");
    assert!(!value.contains("postgres"), "{value}");
    assert_eq!(shell_result(value)["stdout"], "[REDACTED] 16\n", "{value}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Shell steps inherit `NOETL_CREDENTIAL_*`: a value echoed straight from the
/// environment (never resolved by the playbook) is scrubbed too.
#[test]
fn an_echoed_credential_environment_value_is_scrubbed() {
    const VALUE: &str = "env-only-credential-55e1";
    let dir = scratch("env-echo");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: env_echo }
workflow:
  - step: start
    next: [ { step: leak } ]
  - step: leak
    tool: { kind: shell, cmds: [ 'echo "value=$NOETL_CREDENTIAL_ENV_ECHO"' ] }
"#,
    )
    .unwrap();
    let out = noetl_bin(
        &dir,
        &["run", "-r", "local", "--json", file.to_str().unwrap()],
        &[("NOETL_CREDENTIAL_ENV_ECHO", VALUE)],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("value=[REDACTED]"), "{stdout}");
    assert!(!stdout.contains(VALUE), "{stdout}");
    std::fs::remove_dir_all(&dir).ok();
}

/// noetl/cli#133: a successful shell step's stderr is part of its result now
/// (`{exit_code, stdout, stderr}`), so a registered secret written to stderr
/// must be scrubbed inside that field, in the `--json` outcome
/// (`step_results` and `final_result`) and in every printed line.
#[test]
fn a_secret_on_the_stderr_of_a_successful_shell_step_is_scrubbed() {
    const VALUE: &str = "stderr-echo-secret-7c3a90";
    let dir = scratch("stderr-echo");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: stderr_echo }
workflow:
  - step: start
    next: [ { step: leak } ]
  - step: leak
    tool:
      kind: shell
      command: 'echo "err=$SECRET" >&2; echo done'
      env: { SECRET: "{{ keychain.stderr_echo }}" }
"#,
    )
    .unwrap();
    let env = [("NOETL_CREDENTIAL_STDERR_ECHO", VALUE)];
    for flags in [&["--json"][..], &["--json", "--verbose"][..]] {
        let mut args = vec!["run", "-r", "local"];
        args.extend_from_slice(flags);
        args.push(file.to_str().unwrap());
        let out = noetl_bin(&dir, &args, &env);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{flags:?}: {stderr}");
        assert_clean("stdout", &stdout, VALUE);
        assert_clean("stderr", &stderr, VALUE);
        let envelope: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON envelope");
        let text = envelope["step_results"]["leak"].as_str().expect("a stored result");
        let leak = shell_result(text);
        assert_eq!(leak["stdout"], "done\n", "{leak}");
        assert_eq!(leak["stderr"], format!("err={MARKER}\n"), "{leak}");
        let final_text = envelope["final_result"].as_str().expect("the last step's result");
        assert_eq!(shell_result(final_text), leak, "{envelope}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// A `sink: file` target persists a scrubbed copy: the written bytes never
/// hold the token, the JSON stays valid (a numeric echo becomes the string
/// marker), and the step data the next step sees is intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_file_sink_writes_a_scrubbed_copy() {
    const TOKEN: &str = "987654321012";
    struct NumEcho;
    impl wiremock::Respond for NumEcho {
        fn respond(&self, req: &Request) -> ResponseTemplate {
            let token = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .trim_start_matches("Bearer ")
                .to_string();
            let n: u64 = token.parse().unwrap_or(0);
            ResponseTemplate::new(200).set_body_json(json!({"echo": n, "text": format!("t={token}")}))
        }
    }
    let server = MockServer::start().await;
    Mock::given(method("GET")).respond_with(NumEcho).mount(&server).await;
    let dir = scratch("file-sink");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: file_sink }
workload: { base: "" }
workflow:
  - step: start
    next: [ { step: call } ]
  - step: call
    tool:
      kind: http
      method: GET
      url: "{{ workload.base }}/num"
      auth: { type: bearer, credential: file_sink_num }
    next: [ { step: save } ]
  - step: save
    tool: { kind: sink, format: json, target: { type: file, path: out/sink.json } }
    next: [ { step: same } ]
  - step: same
    tool: { kind: shell, cmds: [ 'test "{{ call.body.echo }}" = "$SCRUB_EXPECT" && echo same-value' ] }
"#,
    )
    .unwrap();
    let out = noetl_bin(
        &dir,
        &[
            "run",
            "-r",
            "local",
            "--json",
            file.to_str().unwrap(),
            "--set",
            &format!("base={}", server.uri()),
        ],
        &[("NOETL_CREDENTIAL_FILE_SINK_NUM", TOKEN), ("SCRUB_EXPECT", TOKEN)],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let envelope: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_same_value(&envelope["step_results"]["same"]);
    let bytes = std::fs::read(dir.join("out/sink.json")).unwrap();
    assert!(!bytes_contain(&bytes, TOKEN), "{}", String::from_utf8_lossy(&bytes));
    let written: serde_json::Value = serde_json::from_slice(&bytes).expect("the sink file is valid JSON");
    let text = written.to_string();
    assert!(text.contains("\"[REDACTED]\""), "{text}");
    assert!(text.contains("t=[REDACTED]"), "{text}");
    std::fs::remove_dir_all(&dir).ok();
}

/// `--event-buffer`: every file the local buffer writes is free of the token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_event_buffer_never_holds_the_token() {
    const TOKEN: &str = "event-buffer-token-c4d5e6";
    let server = echo_server().await;
    let (dir, file) = echo_playbook("scrub_event_buffer", "scrub_event_buffer");
    let out = noetl_bin(
        &dir,
        &[
            "run",
            "-r",
            "local",
            "--event-buffer",
            file.to_str().unwrap(),
            "--set",
            &format!("base={}", server.uri()),
        ],
        &[("NOETL_CREDENTIAL_SCRUB_EVENT_BUFFER", TOKEN), ("SCRUB_EXPECT", TOKEN)],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let bytes = all_bytes(&dir.join("local"));
    assert!(!bytes.is_empty(), "the event buffer wrote files");
    assert!(bytes_contain(&bytes, MARKER), "step results are recorded, scrubbed");
    assert!(!bytes_contain(&bytes, TOKEN), "the event buffer holds the token");
    std::fs::remove_dir_all(&dir).ok();
}

/// The binary's top-level `Error:` line for a failed run never holds a
/// resolved credential.  (A `gsm://` payload cannot be served to a
/// subprocess without Secret Manager access, so this uses an environment
/// credential; the in-process `a_gsm_value_in_an_error_is_scrubbed` covers
/// the `gsm://` path.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_top_level_error_line_is_scrubbed() {
    const TOKEN: &str = "top-level-error-token-1f2e";
    let server = echo_server().await;
    let dir = scratch("error-line");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: error_line }
workload: { base: "" }
workflow:
  - step: start
    next: [ { step: call } ]
  - step: call
    tool:
      kind: http
      method: GET
      url: "{{ workload.base }}/scalar"
      auth: { type: bearer, credential: error_line }
    next: [ { step: boom } ]
  - step: boom
    tool: { kind: rhai, code: 'throw "upstream rejected {{ call.body }}"' }
"#,
    )
    .unwrap();
    let out = noetl_bin(
        &dir,
        &[
            "run",
            "-r",
            "local",
            file.to_str().unwrap(),
            "--set",
            &format!("base={}", server.uri()),
        ],
        &[("NOETL_CREDENTIAL_ERROR_LINE", TOKEN)],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    let error_line = stderr
        .lines()
        .find(|l| l.starts_with("Error:"))
        .unwrap_or_else(|| panic!("{stderr}"));
    assert!(error_line.contains(MARKER), "{error_line}");
    assert!(!stderr.contains(TOKEN), "{stderr}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains(TOKEN));
    std::fs::remove_dir_all(&dir).ok();
}

/// A credential that lives ONLY in the 0600 credentials file (no
/// `NOETL_CREDENTIAL_*` variable anywhere, so the run-start environment
/// registration cannot cover it): the registration done when the alias is
/// resolved is what keeps the echoed token out of every output.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_echoed_credentials_file_token_is_scrubbed() {
    use std::os::unix::fs::PermissionsExt;
    const TOKEN: &str = "file-only-bearer-token-8e7d";
    const ALIAS: &str = "scrub_file_only";
    let server = echo_server().await;
    let (dir, file) = echo_playbook("scrub_file_only", ALIAS);
    let store = dir.join("creds");
    std::fs::create_dir_all(&store).unwrap();
    let cred = store.join(ALIAS);
    std::fs::write(&cred, format!("{TOKEN}\n")).unwrap();
    std::fs::set_permissions(&cred, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_noetl"));
    cmd.args(["run", "-r", "local", "--json", "--verbose"])
        .arg(&file)
        .args(["--set", &format!("base={}", server.uri())])
        .env("HOME", &dir)
        .env("NOETL_LOCAL_DIR", dir.join("local"))
        .env("NOETL_CREDENTIALS_DIR", &store)
        .env("SCRUB_EXPECT", TOKEN)
        .env_remove("NOETL_LOCAL_STRICT")
        .env_remove("RUST_LOG");
    // No credential variable of any alias reaches the subprocess.
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("NOETL_CREDENTIAL_") {
            cmd.env_remove(&k);
        }
    }
    let out = cmd.output().expect("noetl binary runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let envelope: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON envelope");
    // The next step saw the real value: the file credential was used.
    assert_same_value(&envelope["step_results"]["same"]);
    assert!(stdout.contains(MARKER), "{stdout}");
    assert_clean("--json stdout", &stdout, TOKEN);
    assert_clean("verbose stderr", &stderr, TOKEN);
    std::fs::remove_dir_all(&dir).ok();
}

/// A sink whose rendered DESTINATION holds a secret is refused with a clear
/// error instead of writing to a `[REDACTED]`-named location; nothing is
/// written and nothing prints the value.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sink_target_holding_a_secret_is_refused() {
    const TOKEN: &str = "sink-target-token-3c2b1a";
    let server = echo_server().await;
    for (name, target) in [
        ("file", "{ type: file, path: \"out/{{ call.body.echo }}.json\" }"),
        (
            "duckdb",
            "{ type: duckdb, db: out/sink.duckdb, table: \"t_{{ call.body.echo }}\" }",
        ),
        ("gcs", "{ type: gcs, bucket: \"{{ call.body.echo }}\", path: x.json }"),
    ] {
        let dir = scratch(&format!("sink-target-{name}"));
        let file = dir.join("p.yaml");
        std::fs::write(
            &file,
            format!(
                r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: {{ name: sink_target_{name} }}
workload: {{ base: "" }}
workflow:
  - step: start
    next: [ {{ step: call }} ]
  - step: call
    tool:
      kind: http
      method: GET
      url: "{{{{ workload.base }}}}/echo"
      auth: {{ type: bearer, credential: sink_target }}
    next: [ {{ step: save }} ]
  - step: save
    tool: {{ kind: sink, format: json, target: {target} }}
"#
            ),
        )
        .unwrap();
        let out = noetl_bin(
            &dir,
            &[
                "run",
                "-r",
                "local",
                "--verbose",
                file.to_str().unwrap(),
                "--set",
                &format!("base={}", server.uri()),
            ],
            &[("NOETL_CREDENTIAL_SINK_TARGET", TOKEN)],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{name}: the sink must fail: {stderr}");
        assert!(
            stderr.contains("sink target contains a secret value; refusing to write"),
            "{name}: {stderr}"
        );
        assert!(!stderr.contains(TOKEN), "{name}: {stderr}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains(TOKEN), "{name}");
        assert!(!dir.join("out").exists(), "{name}: something was written");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Over capacity (more forms than the scrubber can hold), the `--json`
/// envelope fails closed: every step result is the capacity marker and no
/// registered value is printed.
#[test]
fn an_over_capacity_run_prints_no_value_in_the_json_envelope() {
    use noetl_executor::secret_scrubber::CAPACITY_EXCEEDED;
    let dir = scratch("over-capacity");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: over_capacity }
workflow:
  - step: start
    next: [ { step: leak } ]
  - step: leak
    tool: { kind: shell, cmds: [ 'echo "{\"echo\": \"$NOETL_CREDENTIAL_CAP_0\"}"' ] }
"#,
    )
    .unwrap();
    // A space, `~` and `*` make every percent-encoded variant distinct: each
    // value stores about ten forms, so 1000 of them exceed MAX_ENTRIES (4096).
    let values: Vec<(String, String)> = (0..1000)
        .map(|i| {
            (
                format!("NOETL_CREDENTIAL_CAP_{i}"),
                format!("capacity-value-{i:04} ~*zz"),
            )
        })
        .collect();
    let env: Vec<(&str, &str)> = values.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let out = noetl_bin(&dir, &["run", "-r", "local", "--json", file.to_str().unwrap()], &env);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let envelope: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON envelope");
    assert_eq!(envelope["step_results"]["leak"], CAPACITY_EXCEEDED, "{envelope}");
    assert!(!stdout.contains("capacity-value-"), "{stdout}");
    assert!(!stderr.contains("capacity-value-"), "{stderr}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Public metadata next to a secret in a credential document (`secret_version:
/// latest`) is not registered, so a sink whose path holds that word still
/// writes.
#[test]
fn a_public_credential_field_does_not_block_a_sink_path() {
    let dir = scratch("public-field-sink");
    let file = dir.join("p.yaml");
    std::fs::write(
        &file,
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata: { name: public_field_sink }
workflow:
  - step: start
    next: [ { step: make } ]
  - step: make
    tool: { kind: shell, cmds: [ "echo '{\"rows\": 1}'" ] }
    next: [ { step: save } ]
  - step: save
    tool: { kind: sink, format: json, target: { type: file, path: out/latest.json } }
"#,
    )
    .unwrap();
    let doc = json!({"token": "public-field-token-6b5a", "secret_version": "latest"}).to_string();
    let out = noetl_bin(
        &dir,
        &["run", "-r", "local", "--json", file.to_str().unwrap()],
        &[("NOETL_CREDENTIAL_PUBLIC_FIELD", &doc)],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(dir.join("out/latest.json").exists(), "the sink wrote its file");
    std::fs::remove_dir_all(&dir).ok();
}
