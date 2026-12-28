//! `kind: object_store` on the local runtime through the real binary, against
//! in-process fakes of the GCS JSON API and the S3 REST API: every operation,
//! credentials (literal, templated, alias, none), verbatim rendering, bundle
//! checks and leaks.  Nothing here reaches the network.
#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const SECRET_A: &str = "os-secret-tenant-a-91c2";
const SECRET_B: &str = "os-secret-tenant-b-7fe0";

#[derive(Default)]
struct State {
    buckets: BTreeSet<String>,
    /// `<bucket>/<key>` -> bytes.
    objects: BTreeMap<String, Vec<u8>>,
}

/// A store answering both APIs: GCS under `/storage` and `/upload`, S3
/// (path-style) everywhere else.
#[derive(Clone, Default)]
struct FakeStore(Arc<Mutex<State>>);

impl FakeStore {
    async fn start() -> (Self, MockServer) {
        let store = Self::default();
        let server = MockServer::start().await;
        Mock::given(any()).respond_with(store.clone()).mount(&server).await;
        (store, server)
    }

    fn object(&self, name: &str) -> Option<Vec<u8>> {
        self.0.lock().unwrap().objects.get(name).cloned()
    }

    fn text(&self, name: &str) -> String {
        let bytes = self.object(name).unwrap_or_else(|| panic!("no object {name}"));
        String::from_utf8(bytes).unwrap()
    }

    fn put(&self, name: &str, bytes: &[u8]) {
        self.0.lock().unwrap().objects.insert(name.to_string(), bytes.to_vec());
    }

    fn buckets(&self) -> Vec<String> {
        self.0.lock().unwrap().buckets.iter().cloned().collect()
    }
}

impl Respond for FakeStore {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.0.lock().unwrap();
        let path = request.url.path();
        if path.starts_with("/storage/") || path.starts_with("/upload/") {
            gcs(&mut state, request)
        } else {
            s3(&mut state, request)
        }
    }
}

fn keys_in<'a>(state: &'a State, bucket: &str) -> Vec<(&'a str, usize)> {
    let prefix = format!("{bucket}/");
    state
        .objects
        .iter()
        .filter_map(|(name, bytes)| Some((name.strip_prefix(&prefix)?, bytes.len())))
        .collect()
}

fn s3(state: &mut State, request: &Request) -> ResponseTemplate {
    let xml = |body: String| ResponseTemplate::new(200).set_body_raw(body, "application/xml");
    let name = request.url.path().trim_start_matches('/').to_string();
    let is_object = name.contains('/');
    match (request.method.as_str(), is_object) {
        ("PUT", false) => {
            state.buckets.insert(name);
            ResponseTemplate::new(200)
        }
        ("DELETE", false) => {
            state.buckets.remove(&name);
            ResponseTemplate::new(204)
        }
        ("GET", false) if name.is_empty() => {
            let buckets: String = state
                .buckets
                .iter()
                .map(|b| format!("<Bucket><Name>{b}</Name></Bucket>"))
                .collect();
            xml(format!(
                "<ListAllMyBucketsResult><Buckets>{buckets}</Buckets></ListAllMyBucketsResult>"
            ))
        }
        ("GET", false) => {
            let contents: String = keys_in(state, &name)
                .into_iter()
                .map(|(key, size)| format!("<Contents><Key>{key}</Key><Size>{size}</Size></Contents>"))
                .collect();
            xml(format!(
                "<ListBucketResult><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
            ))
        }
        ("PUT", true) => {
            state.objects.insert(name, request.body.clone());
            ResponseTemplate::new(200).insert_header("etag", "\"e1\"")
        }
        ("GET" | "HEAD", true) => match state.objects.get(&name) {
            Some(bytes) => ResponseTemplate::new(200).set_body_raw(bytes.clone(), "text/plain"),
            None => ResponseTemplate::new(404)
                .set_body_raw("<Error><Code>NoSuchKey</Code></Error>".to_string(), "application/xml"),
        },
        ("DELETE", true) => {
            state.objects.remove(&name);
            ResponseTemplate::new(204)
        }
        _ => ResponseTemplate::new(501),
    }
}

fn gcs(state: &mut State, request: &Request) -> ResponseTemplate {
    let path = request.url.path().to_string();
    let query: BTreeMap<String, String> = request.url.query_pairs().into_owned().collect();
    let ok = |body: Value| ResponseTemplate::new(200).set_body_json(body);
    let method = request.method.as_str();
    if let Some(bucket) = path
        .strip_prefix("/upload/storage/v1/b/")
        .and_then(|p| p.strip_suffix("/o"))
    {
        state
            .objects
            .insert(format!("{bucket}/{}", query["name"]), multipart_payload(&request.body));
        return ok(json!({"name": query["name"], "generation": "1", "etag": "e1"}));
    }
    let rest = path.strip_prefix("/storage/v1/b").unwrap_or_default();
    let rest = rest.trim_start_matches('/');
    let Some((bucket, object)) = rest.split_once("/o") else {
        return match method {
            "POST" => {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                state.buckets.insert(body["name"].as_str().unwrap().to_string());
                ok(json!({"name": body["name"], "location": "US"}))
            }
            "GET" => {
                let items: Vec<Value> = state.buckets.iter().map(|b| json!({"name": b})).collect();
                ok(json!({"items": items}))
            }
            _ => {
                state.buckets.remove(rest);
                ResponseTemplate::new(204)
            }
        };
    };
    if object.is_empty() {
        let items: Vec<Value> = keys_in(state, bucket)
            .into_iter()
            .map(|(key, size)| json!({"name": key, "size": size.to_string()}))
            .collect();
        return ok(json!({"items": items}));
    }
    let name = format!("{bucket}{object}");
    let Some(bytes) = state.objects.get(&name).cloned() else {
        return ResponseTemplate::new(404).set_body_json(json!({"error": {"code": 404}}));
    };
    if method == "DELETE" {
        state.objects.remove(&name);
        return ResponseTemplate::new(204);
    }
    if query.get("alt").map(String::as_str) == Some("media") {
        return ResponseTemplate::new(200).set_body_raw(bytes, "text/plain");
    }
    ok(json!({"name": name, "size": bytes.len().to_string(), "generation": "1"}))
}

/// The second part of a `multipart/related` upload.
fn multipart_payload(body: &[u8]) -> Vec<u8> {
    let find = |from: usize, needle: &[u8]| {
        body[from..]
            .windows(needle.len())
            .position(|w| w == needle)
            .map(|at| from + at + needle.len())
            .unwrap()
    };
    let start = find(find(0, b"\r\n\r\n"), b"\r\n\r\n");
    let end = body.windows(4).rposition(|w| w == b"\r\n--").unwrap();
    body[start..end].to_vec()
}

/// A scratch directory: the playbook in `dir`, `HOME` and the process's
/// working directory elsewhere, so relative paths prove what they resolve
/// against.
struct Project {
    root: tempfile::TempDir,
}

impl Project {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for sub in ["pb", "home", "outside"] {
            std::fs::create_dir_all(root.path().join(sub)).unwrap();
        }
        Self { root }
    }

    fn dir(&self) -> PathBuf {
        self.root.path().join("pb")
    }

    fn outside(&self) -> PathBuf {
        self.root.path().join("outside")
    }

    fn write(&self, yaml: &str) -> PathBuf {
        let file = self.dir().join("p.yaml");
        std::fs::write(&file, yaml).unwrap();
        file
    }

    fn noetl(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let home = self.root.path().join("home");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_noetl"));
        cmd.args(args)
            .current_dir(&home)
            .env("HOME", &home)
            .env("NOETL_LOCAL_DIR", home.join("local"))
            .env("NOETL_CREDENTIALS_DIR", home.join("creds"))
            .env("NO_PROXY", "127.0.0.1");
        for name in [
            "NOETL_LOCAL_STRICT",
            "NOETL_BUNDLE_CAPABILITIES",
            "RUST_LOG",
            "STORAGE_EMULATOR_HOST",
            "GOOGLE_CLOUD_PROJECT",
            "GCLOUD_PROJECT",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_REGION",
            "AWS_DEFAULT_REGION",
            "AWS_ENDPOINT_URL",
            "AWS_ENDPOINT_URL_S3",
        ] {
            cmd.env_remove(name);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.output().expect("noetl binary runs")
    }

    fn run(&self, yaml: &str, env: &[(&str, &str)]) -> Output {
        let file = self.write(yaml);
        self.noetl(&["run", "-r", "local", "--json", "--verbose", path_str(&file)], env)
    }

    /// Every byte the run persisted (event log, results).
    fn persisted(&self) -> String {
        fn collect(dir: &Path, out: &mut Vec<u8>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    collect(&path, out);
                } else {
                    out.extend(std::fs::read(&path).unwrap_or_default());
                }
            }
        }
        let mut out = Vec::new();
        collect(&self.root.path().join("home"), &mut out);
        String::from_utf8_lossy(&out).into_owned()
    }
}

fn path_str(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// A playbook running `steps` (name, inline `tool:` YAML) in order.  The
/// first one should be named `start`.
fn playbook(head: &str, steps: &[(&str, String)]) -> String {
    let mut out = format!("apiVersion: noetl.io/v2\nkind: Playbook\nmetadata: {{ name: os }}\n{head}workflow:\n");
    for (i, (name, tool)) in steps.iter().enumerate() {
        out.push_str(&format!("  - step: {name}\n    tool: {tool}\n"));
        if let Some((next, _)) = steps.get(i + 1) {
            out.push_str(&format!("    next: {{ arcs: [ {{ step: {next} }} ] }}\n"));
        }
    }
    out
}

/// An inline object_store tool on `endpoint` with literal S3 keys.
fn s3_tool(server: &MockServer, fields: &str) -> String {
    format!(
        "{{ kind: object_store, provider: s3, endpoint: \"{}\", region: us-east-1, auth: {{ access_key_id: AKID, \
         secret_access_key: {SECRET_A} }}, {fields} }}",
        server.uri()
    )
}

fn gcs_tool(fields: &str) -> String {
    format!("{{ kind: object_store, provider: gcs, {fields} }}")
}

async fn authorizations(server: &MockServer) -> Vec<(String, String)> {
    let requests = server.received_requests().await.unwrap();
    requests
        .iter()
        .map(|r| {
            let auth = r.headers.get("authorization").map(|v| v.to_str().unwrap());
            (r.url.path().to_string(), auth.unwrap_or_default().to_string())
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn s3_runs_all_eight_operations() {
    let (store, server) = FakeStore::start().await;
    let project = Project::new();
    let payload = [0u8, 159, 146, 150, b'\n'];
    std::fs::write(project.dir().join("in.bin"), payload).unwrap();
    let steps = [
        ("start", "operation: bucket_create, bucket: acme"),
        ("spare", "operation: bucket_create, bucket: spare"),
        (
            "put",
            "operation: object_put, bucket: acme, key: a.txt, content: \"true\"",
        ),
        (
            "upload",
            "operation: object_put, bucket: acme, key: up.bin, file_path: ./in.bin",
        ),
        ("head", "operation: object_head, bucket: acme, key: a.txt"),
        ("fetch", "operation: object_get, bucket: acme, key: a.txt"),
        (
            "copy",
            "operation: object_put, bucket: acme, key: copy.txt, content: \"{{ fetch.content }}|{{ head.exists }}\\n\"",
        ),
        (
            "download",
            "operation: object_get, bucket: acme, key: up.bin, file_path: out/new/up.bin",
        ),
        ("list", "operation: object_list, bucket: acme"),
        (
            "count",
            "operation: object_put, bucket: acme, key: count, content: \"{{ list.count }}\"",
        ),
        ("delete", "operation: object_delete, bucket: acme, key: a.txt"),
        ("drop", "operation: bucket_delete, bucket: spare"),
        ("buckets", "operation: bucket_list"),
        (
            "total",
            "operation: object_put, bucket: acme, key: buckets, content: \"{{ buckets.count }}\"",
        ),
    ]
    .map(|(name, fields)| (name, s3_tool(&server, fields)));
    let out = project.run(&playbook("", &steps), &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(store.buckets(), ["acme"]);
    assert!(store.object("acme/a.txt").is_none());
    assert_eq!(store.object("acme/up.bin").unwrap(), payload);
    assert_eq!(store.text("acme/copy.txt"), "true|True\n");
    assert_eq!(store.text("acme/count"), "3");
    assert_eq!(store.text("acme/buckets"), "1");
    assert_eq!(std::fs::read(project.dir().join("out/new/up.bin")).unwrap(), payload);
    for (path, auth) in authorizations(&server).await {
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKID/"), "{path}: {auth}");
    }
    assert!(!text(&out).contains(SECRET_A), "{}", text(&out));
    assert!(!project.persisted().contains(SECRET_A));
}

/// `STORAGE_EMULATOR_HOST`: anonymous, and an alias playbook runs with no
/// local secret.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_gcs_emulator_needs_no_credentials() {
    let (store, server) = FakeStore::start().await;
    let project = Project::new();
    std::fs::write(project.dir().join("in.txt"), "from file\n").unwrap();
    let steps = [
        (
            "start",
            "operation: bucket_create, project: demo, bucket: acme, auth: tenant_a",
        ),
        (
            "put",
            "operation: object_put, bucket: acme, key: a.txt, content: hello, auth: tenant_a",
        ),
        (
            "upload",
            "operation: object_put, bucket: acme, key: b.txt, file_path: in.txt, auth: { credential: tenant_a }",
        ),
        ("fetch", "operation: object_get, bucket: acme, key: a.txt"),
        (
            "copy",
            "operation: object_put, bucket: acme, key: c.txt, content: \"{{ fetch.content }}!\"",
        ),
        (
            "download",
            "operation: object_get, bucket: acme, key: b.txt, file_path: out.txt",
        ),
        ("head", "operation: object_head, bucket: acme, key: a.txt"),
        ("list", "operation: object_list, bucket: acme"),
        ("delete", "operation: object_delete, bucket: acme, key: a.txt"),
        ("buckets", "operation: bucket_list, project: demo"),
        ("drop", "operation: bucket_delete, bucket: acme"),
    ]
    .map(|(name, fields)| (name, gcs_tool(fields)));
    let host = server.address().to_string();
    let out = project.run(&playbook("", &steps), &[("STORAGE_EMULATOR_HOST", host.as_str())]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(store.object("acme/a.txt").is_none());
    assert_eq!(store.text("acme/b.txt"), "from file\n");
    assert_eq!(store.text("acme/c.txt"), "hello!");
    assert_eq!(
        std::fs::read_to_string(project.dir().join("out.txt")).unwrap(),
        "from file\n"
    );
    assert!(store.buckets().is_empty());
    let requests = authorizations(&server).await;
    assert_eq!(requests.len(), 11);
    assert!(requests.iter().all(|(_, auth)| auth.is_empty()), "{requests:?}");
}

/// A plain `http://` GCS endpoint is anonymous without `auth`; credentials
/// are never sent there, not even dropped silently.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plaintext_gcs_endpoint_is_anonymous_or_an_error() {
    let (store, server) = FakeStore::start().await;
    let project = Project::new();
    let put = format!(
        "endpoint: \"{}\", operation: object_put, bucket: acme, key: k, content: v",
        server.uri()
    );
    let out = project.run(&playbook("", &[("start", gcs_tool(&put))]), &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(store.text("acme/k"), "v");
    assert_eq!(authorizations(&server).await.len(), 1);

    let with_token = format!("{put}, auth: {{ token: {SECRET_A} }}");
    let out = project.run(&playbook("", &[("start", gcs_tool(&with_token))]), &[]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("plaintext http://"), "{}", text(&out));
    assert!(!text(&out).contains(SECRET_A), "{}", text(&out));
    assert_eq!(authorizations(&server).await.len(), 1, "nothing was sent");
}

/// Root `keychain:` entries interpolated into `auth`, in a single tool and in
/// a pipeline: each request is signed as its own tenant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_tenants_use_their_own_templated_credentials() {
    let (store, server) = FakeStore::start().await;
    let project = Project::new();
    let head = "workload: { report: { rate: 2.5, gone: null } }\nkeychain:\n  \
                - { name: tenant_a, credential: stored_a }\n  - { name: tenant_b, credential: stored_b }\n";
    let tool = |extra: &str, auth: &str| {
        format!(
            "{{ {extra}kind: object_store, provider: s3, endpoint: \"{}\", operation: object_put, auth: {auth}, ",
            server.uri()
        )
    };
    let fields_a = "{ access_key_id: \"{{ keychain.tenant_a.access_key_id }}\", \
                    secret_access_key: \"{{ keychain.tenant_a.secret_access_key }}\" }";
    let whole_b = "\"{{ keychain.tenant_b }}\"";
    let steps = [
        (
            "start",
            tool("", fields_a) + "bucket: tenant-a, key: report.json, content: \"{{ workload.report }}\" }",
        ),
        (
            "pipe",
            format!(
                "[ {} bucket: tenant-b, key: one, content: x }}, {{ two: {} bucket: tenant-a, key: two, content: \
                 \"{{{{ keychain.tenant_a.note }}}}\" }} }} ]",
                tool("name: one, ", whole_b),
                tool("", fields_a)
            ),
        ),
        (
            "alias",
            tool("", "tenant_b") + "bucket: tenant-b, key: alias, content: y }",
        ),
    ];
    // The note holds template markers: they are data, never evaluated.
    let note = r#"n{{ workload.report }} {"o":{}}"#;
    let a = json!({"access_key_id": "AKIDTENANTA", "secret_access_key": SECRET_A, "note": note}).to_string();
    let b = json!({"access_key_id": "AKIDTENANTB", "secret_access_key": SECRET_B}).to_string();
    let out = project.run(
        &playbook(head, &steps),
        &[
            ("NOETL_CREDENTIAL_STORED_A", a.as_str()),
            ("NOETL_CREDENTIAL_STORED_B", b.as_str()),
        ],
    );
    assert!(out.status.success(), "{}", text(&out));
    let report: Value = serde_json::from_str(&store.text("tenant-a/report.json")).unwrap();
    assert_eq!(report, json!({"rate": 2.5, "gone": null}));
    assert_eq!(store.text("tenant-a/two"), note);
    let requests = authorizations(&server).await;
    assert_eq!(requests.len(), 4);
    for (path, auth) in requests {
        let id = if path.starts_with("/tenant-a/") {
            "AKIDTENANTA"
        } else {
            "AKIDTENANTB"
        };
        assert!(auth.contains(&format!("Credential={id}/")), "{path}: {auth}");
    }
    for secret in [SECRET_A, SECRET_B] {
        assert!(!text(&out).contains(secret), "{}", text(&out));
        assert!(!project.persisted().contains(secret));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undefined_credential_sends_no_request() {
    let (_store, server) = FakeStore::start().await;
    let project = Project::new();
    let tool = |auth: &str| {
        format!(
            "{{ kind: object_store, provider: s3, endpoint: \"{}\", operation: bucket_list, auth: {auth} }}",
            server.uri()
        )
    };
    let templated = tool("{ access_key_id: AKID, secret_access_key: \"{{ keychain.nope.secret }}\" }");
    let out = project.run(&playbook("", &[("start", templated.clone())]), &[]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("nope"), "{}", text(&out));
    let pipeline = format!("[ {{ only: {templated} }} ]");
    let out = project.run(&playbook("", &[("start", pipeline)]), &[]);
    assert!(!out.status.success(), "{}", text(&out));

    // A variable that renders blank is an error, not ambient credentials.
    let blank = tool("\"{{ workload.unset }}\"");
    let ambient = [("AWS_ACCESS_KEY_ID", "AMBIENT"), ("AWS_SECRET_ACCESS_KEY", SECRET_B)];
    let out = project.run(&playbook("", &[("start", blank)]), &ambient);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("blank or null"), "{}", text(&out));

    // A token given as `auth:` text reads as an alias; it is not echoed.
    let pasted = "\"{{ workload.pasted }}\"";
    let head = "workload: { pasted: pasted-token-40b1 }\n";
    let out = project.run(&playbook(head, &[("start", tool(pasted))]), &[]);
    assert!(!out.status.success(), "{}", text(&out));
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stderr.contains("its name is not echoed"), "{stderr}");
    assert!(!stderr.contains("pasted-token-40b1"), "{stderr}");
    assert!(authorizations(&server).await.is_empty());
}

/// Text stays text, byte for byte; only a lone expression holding a map or a
/// list becomes JSON.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strings_are_rendered_verbatim() {
    let (store, server) = FakeStore::start().await;
    let project = Project::new();
    let head = "workload:\n  id: \"007\"\n  flag: \"true\"\n  text: '{\"a\":  1}'\n  doc: { a: 1, b: [2.5, null] }\n";
    let cases = [
        ("\"007\"", "\"{{ workload.id }}\""),
        ("\"true\"", "\"{{ workload.flag }}\""),
        ("\"{{ workload.id }}.lit\"", "\"007\""),
        ("\"{{ workload.flag }}.lit\"", "\"true\""),
        ("json-text", "\"{{ workload.text }}\""),
        ("json-literal", "'{\"b\":  2}'"),
        ("mixed", "\" {{ workload.id }}{{ workload.flag }} \""),
        ("newline", "\"line {{ workload.id }}\\n\""),
        ("lone", "\"{{ workload.doc }}\""),
        ("tojson", "\"{{ workload.doc | tojson }}\\n\""),
        ("inline", "{ id: \"{{ workload.id }}\", rows: 42 }"),
        // Map keys are data: this alias does not exist and is not looked up.
        ("literal-key", "{ \"{{ keychain.missing.value }}\": ok }"),
        (
            "computed",
            "\"{{ {'rate': workload.doc.b[0], 'gone': workload.doc.b[1]} }}\"",
        ),
    ];
    let names: Vec<String> = (0..cases.len())
        .map(|i| if i == 0 { "start".to_string() } else { format!("s{i}") })
        .collect();
    let steps: Vec<(&str, String)> = names
        .iter()
        .zip(&cases)
        .map(|(name, (key, content))| {
            let fields = format!("operation: object_put, bucket: acme, key: {key}, content: {content}");
            (name.as_str(), s3_tool(&server, &fields))
        })
        .collect();
    let out = project.run(&playbook(head, &steps), &[]);
    assert!(out.status.success(), "{}", text(&out));
    for (key, want) in [
        ("007", "007"),
        ("true", "true"),
        ("007.lit", "007"),
        ("true.lit", "true"),
        ("json-text", "{\"a\":  1}"),
        ("json-literal", "{\"b\":  2}"),
        ("mixed", " 007true "),
        ("newline", "line 007\n"),
    ] {
        assert_eq!(store.text(&format!("acme/{key}")), want, "{key}");
    }
    let parsed = |key: &str| serde_json::from_str::<Value>(&store.text(&format!("acme/{key}"))).unwrap();
    assert_eq!(parsed("lone"), json!({"a": 1, "b": [2.5, null]}));
    assert_eq!(parsed("inline"), json!({"id": "007", "rows": 42}));
    assert_eq!(parsed("literal-key"), json!({"{{ keychain.missing.value }}": "ok"}));
    assert_eq!(parsed("computed"), json!({"rate": 2.5, "gone": null}));
    assert!(store.text("acme/tojson").ends_with("}\n"));
}

/// Codex r3 P2: `keychain.*` in a raw block, a string literal or a comment is
/// uploaded as text, never looked up; a real reference next to it resolves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn literal_keychain_text_is_not_looked_up() {
    let (store, server) = FakeStore::start().await;
    let project = Project::new();
    let head = "workload: { id: \"007\" }\nkeychain:\n  - { name: real, credential: stored_real }\n";
    let cases = [
        (
            "start",
            "{% raw %}{{ keychain.missing.value }}{% endraw %}",
            "{{ keychain.missing.value }}",
        ),
        ("literal", "{{ 'keychain.missing.value' }}", "keychain.missing.value"),
        ("comment", "a{# keychain.missing.value #}{{ workload.id }}", "a007"),
        (
            "mixed",
            "{{ 'keychain.missing.value=' ~ keychain.real.note }}",
            "keychain.missing.value=n1",
        ),
        ("subscript", "{{ keychain['real'].note }}", "n1"),
    ];
    let put =
        |key: &str, content: &str| format!("operation: object_put, bucket: acme, key: {key}, content: \"{content}\"");
    let mut steps: Vec<(&str, String)> = cases
        .iter()
        .map(|(name, content, _)| (*name, s3_tool(&server, &put(name, content))))
        .collect();
    steps.push((
        "pipe",
        format!("[ {{ only: {} }} ]", s3_tool(&server, &put("pipe", cases[0].1))),
    ));
    let real = json!({"note": "n1"}).to_string();
    let out = project.run(
        &playbook(head, &steps),
        &[("NOETL_CREDENTIAL_STORED_REAL", real.as_str())],
    );
    assert!(out.status.success(), "{}", text(&out));
    for (key, _, want) in cases {
        assert_eq!(store.text(&format!("acme/{key}")), want, "{key}");
    }
    assert_eq!(store.text("acme/pipe"), cases[0].2);
}

/// Codex r4 P2: a pipeline task's label, and an `args` its `input` hides, are
/// never rendered, so an alias they name is not looked up; without `input`,
/// `args` is rendered and the alias must resolve.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unrendered_pipeline_task_fields_are_not_looked_up() {
    let (store, server) = FakeStore::start().await;
    let project = Project::new();
    let missing = "\"{{ keychain.missing.value }}\"";
    let put = |key: &str, fields: &str| {
        let fields = format!("operation: object_put, bucket: acme, key: {key}, content: \"{{{{ a }}}}\", {fields}");
        s3_tool(&server, &fields)
    };
    // `{ name: <label>, kind: ... }`
    let flat = |label: &str, tool: String| format!("[ {{ name: {label}, {} ]", tool.trim_start_matches('{'));
    let nested = |label: &str, tool: String| format!("[ {{ {label}: {tool} }} ]");
    let both = format!("input: {{ a: hi }}, args: {{ x: {missing} }}");
    let steps = [
        ("start", flat("one", put("flat-args", &both))),
        ("s1", nested("one", put("nested-args", &both))),
        ("s2", flat(missing, put("flat-label", "input: { a: hi }"))),
        ("s3", nested(missing, put("nested-label", "input: { a: hi }"))),
    ];
    let out = project.run(&playbook("", &steps), &[]);
    assert!(out.status.success(), "{}", text(&out));
    for key in ["flat-args", "nested-args", "flat-label", "nested-label"] {
        assert_eq!(store.text(&format!("acme/{key}")), "hi", "{key}");
    }

    let args = format!("args: {{ a: {missing} }}");
    for tool in [flat("one", put("no", &args)), nested("one", put("no", &args))] {
        let out = project.run(&playbook("", &[("start", tool.clone())]), &[]);
        assert!(!out.status.success(), "{tool}");
        assert!(text(&out).contains("missing"), "{}", text(&out));
        assert!(store.object("acme/no").is_none(), "{tool}");
    }
}

/// Compile `yaml` with the binary, and run the bundle with `extra`.
fn compile(project: &Project, yaml: &str) -> (PathBuf, String) {
    let file = project.write(yaml);
    let bundle = project.dir().join("app.noetl");
    let out = project.noetl(&["compile", path_str(&file), "-o", path_str(&bundle), "-q"], &[]);
    assert!(out.status.success(), "{}", text(&out));
    (bundle, text(&out))
}

fn run_bundle(project: &Project, bundle: &Path, extra: &[&str]) -> Output {
    let mut args = vec!["run", path_str(bundle), "-r", "local", "--json"];
    args.extend(extra);
    project.noetl(&args, &[])
}

const ENFORCE: &[&str] = &["--capabilities", "enforce"];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_enforced_bundle_refuses_an_undeclared_host() {
    let (store, server) = FakeStore::start().await;
    store.put("acme/k", b"v");
    let project = Project::new();
    let get = "operation: object_get, bucket: acme, key: k";

    // A literal endpoint is declared.
    let (bundle, _) = compile(&project, &playbook("", &[("start", s3_tool(&server, get))]));
    let out = run_bundle(&project, &bundle, ENFORCE);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(authorizations(&server).await.len(), 1);

    // A templated one is not: compile says so, enforcement refuses it before
    // any request, and the operator can allow it.
    let head = format!("workload: {{ store: \"{}\" }}\n", server.uri());
    let templated = gcs_tool(&format!("endpoint: \"{{{{ workload.store }}}}\", {get}"));
    let (bundle, warnings) = compile(&project, &playbook(&head, &[("start", templated)]));
    assert!(
        warnings.contains("step `start`") && warnings.contains("`endpoint` is a template"),
        "{warnings}"
    );
    let out = run_bundle(&project, &bundle, ENFORCE);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("host `127.0.0.1`"), "{}", text(&out));
    assert_eq!(authorizations(&server).await.len(), 1, "nothing was sent");
    let out = run_bundle(
        &project,
        &bundle,
        &["--capabilities", "enforce", "--allow-host", "127.0.0.1"],
    );
    assert!(out.status.success(), "{}", text(&out));

    // An endpoint that comes with the credential is checked too.
    let tool = "{ kind: object_store, provider: gcs, operation: object_list, bucket: acme, auth: tenant }".to_string();
    let (bundle, _) = compile(&project, &playbook("", &[("start", tool)]));
    let document = json!({"token": SECRET_A, "endpoint": "https://elsewhere.invalid"}).to_string();
    let args = ["run", path_str(&bundle), "-r", "local", "--capabilities", "enforce"];
    let out = project.noetl(&args, &[("NOETL_CREDENTIAL_TENANT", document.as_str())]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("host `elsewhere.invalid`"), "{}", text(&out));
    assert!(!text(&out).contains(SECRET_A), "{}", text(&out));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_enforced_bundle_keeps_files_in_its_data_directory() {
    let (store, server) = FakeStore::start().await;
    store.put("acme/k", b"downloaded");
    let project = Project::new();
    let outside = project.outside();
    std::fs::write(outside.join("private"), "private").unwrap();
    std::os::unix::fs::symlink(&outside, project.dir().join("link")).unwrap();
    let get = |file: &str| {
        let fields = format!("operation: object_get, bucket: acme, key: k, file_path: \"{file}\"");
        compile(&project, &playbook("", &[("start", s3_tool(&server, &fields))])).0
    };

    let out = run_bundle(&project, &get("in/side.txt"), ENFORCE);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(project.dir().join("in/side.txt")).unwrap(),
        "downloaded"
    );
    let sent = authorizations(&server).await.len();

    let absolute = outside.join("new");
    for file in ["../outside/new", "link/new", path_str(&absolute)] {
        let out = run_bundle(&project, &get(file), ENFORCE);
        assert!(!out.status.success(), "{file}: {}", text(&out));
        assert!(text(&out).contains("data directory"), "{file}: {}", text(&out));
        assert!(!absolute.exists(), "{file}");
    }
    let put = "operation: object_put, bucket: acme, key: stolen, file_path: link/private";
    let (bundle, _) = compile(&project, &playbook("", &[("start", s3_tool(&server, put))]));
    let out = run_bundle(&project, &bundle, ENFORCE);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(store.object("acme/stolen").is_none());
    assert_eq!(authorizations(&server).await.len(), sent, "nothing was sent");

    // `warn` reports it and runs.
    let out = run_bundle(&project, &get("link/new"), &["--capabilities", "warn"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("data directory"), "{}", text(&out));
    assert_eq!(std::fs::read_to_string(&absolute).unwrap(), "downloaded");
}

/// Codex r6 P2: an unquoted numeric `file_path` is the file `"2026"` names,
/// relative to the playbook and confined like it, never to the process's
/// working directory.  Other non-strings stay refused by the tool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_numeric_file_path_is_relative_to_the_playbook() {
    let (store, server) = FakeStore::start().await;
    store.put("acme/k", b"downloaded");
    let project = Project::new();
    let cwd = project.root.path().join("home");
    std::fs::write(project.dir().join("2026"), "playbook's").unwrap();
    std::fs::write(cwd.join("2026"), "cwd's").unwrap();
    let steps = [
        ("start", "operation: object_put, bucket: acme, key: up, file_path: 2026"),
        ("get", "operation: object_get, bucket: acme, key: k, file_path: 2027"),
    ]
    .map(|(name, fields)| (name, s3_tool(&server, fields)));
    let yaml = playbook("", &steps);

    let out = project.run(&yaml, &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(store.text("acme/up"), "playbook's");
    let downloaded = project.dir().join("2027");
    assert_eq!(std::fs::read_to_string(&downloaded).unwrap(), "downloaded");
    assert!(!cwd.join("2027").exists());

    // The same from an enforced bundle, which accepts both files.
    std::fs::remove_file(&downloaded).unwrap();
    store.put("acme/up", b"");
    let (bundle, _) = compile(&project, &yaml);
    let out = run_bundle(&project, &bundle, ENFORCE);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(store.text("acme/up"), "playbook's");
    assert_eq!(std::fs::read_to_string(&downloaded).unwrap(), "downloaded");
    let sent = authorizations(&server).await.len();

    // A numeric name does not get around confinement.
    std::fs::write(project.outside().join("private"), "private").unwrap();
    std::os::unix::fs::symlink(project.outside().join("private"), project.dir().join("2028")).unwrap();
    let put = "operation: object_put, bucket: acme, key: stolen, file_path: 2028";
    let (bundle, _) = compile(&project, &playbook("", &[("start", s3_tool(&server, put))]));
    let out = run_bundle(&project, &bundle, ENFORCE);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("data directory"), "{}", text(&out));
    assert!(store.object("acme/stolen").is_none());

    // Not text to the tool: refused, not turned into a path.
    let boolean = s3_tool(&server, "operation: object_get, bucket: acme, key: k, file_path: true");
    let key_file = gcs_tool("operation: object_list, bucket: acme, auth: { service_account_file: 2026 }");
    for (tool, key) in [(boolean, "file_path"), (key_file, "service_account_file")] {
        let out = project.run(&playbook("", &[("start", tool)]), &[]);
        assert!(!out.status.success(), "{key}: {}", text(&out));
        assert!(text(&out).contains(key), "{key}: {}", text(&out));
        assert!(text(&out).contains("string"), "{key}: {}", text(&out));
    }
    assert_eq!(authorizations(&server).await.len(), sent, "nothing was sent");
}

/// A relative `service_account_file` in an aliased credential is relative to
/// the playbook, not to the process: confinement accepts it there, and the
/// tool then opens it there.
#[test]
fn an_aliased_service_account_file_is_relative_to_the_playbook() {
    let project = Project::new();
    let tool = gcs_tool("operation: object_list, bucket: acme, auth: tenant");
    let (bundle, _) = compile(&project, &playbook("", &[("start", tool.clone())]));
    // Not a key, so the tool stops at reading it and nothing is sent.
    std::fs::create_dir_all(project.dir().join("keys")).unwrap();
    std::fs::write(project.dir().join("keys/sa.json"), "{}").unwrap();
    let run = |file: &Path, path: &str, extra: &[&str]| {
        let document = json!({"service_account_file": path}).to_string();
        let mut args = vec!["run", path_str(file), "-r", "local"];
        args.extend(extra);
        let out = project.noetl(&args, &[("NOETL_CREDENTIAL_TENANT", document.as_str())]);
        assert!(!out.status.success(), "{path}: {}", text(&out));
        text(&out)
    };

    let found = run(&bundle, "keys/sa.json", ENFORCE);
    assert!(!found.contains("data directory"), "{found}");
    assert!(found.contains("service-account key is not usable"), "{found}");
    // The same without a bundle; a file that is not there is reported.
    let file = project.write(&playbook("", &[("start", tool)]));
    let found = run(&file, "keys/sa.json", &[]);
    assert!(found.contains("service-account key is not usable"), "{found}");
    let absent = run(&file, "keys/absent.json", &[]);
    assert!(absent.contains("cannot be read"), "{absent}");

    let outside = run(&bundle, "../outside/sa.json", ENFORCE);
    assert!(outside.contains("data directory"), "{outside}");
}

/// `noetl dsl validate --runtime local --strict` accepts good fixtures and
/// refuses misspelt, unknown and wrong-provider keys, without echoing values.
#[test]
fn strict_validation() {
    let project = Project::new();
    let validate = |tool: &str| {
        let file = project.write(&playbook("", &[("start", tool.to_string())]));
        project.noetl(
            &["dsl", "validate", "--runtime", "local", "--strict", path_str(&file)],
            &[],
        )
    };
    let gcs = "kind: object_store, provider: gcs, operation: object_put, bucket: acme, key: k";
    let s3 = "kind: object_store, provider: s3, operation: object_list, bucket: acme";
    for good in [
        format!("{{ {gcs}, content: {{ a: 1 }}, metadata: {{ source: noetl }}, retry: {{ max_retries: 2 }} }}"),
        format!("{{ {gcs}, file_path: ./a.csv, auth: {{ token: \"{{{{ keychain.t.token }}}}\" }} }}"),
        format!("{{ {s3}, region: eu-west-1, prefix: in/, delimiter: /, max_results: 10, auth: tenant }}"),
        format!("[ {{ name: one, {s3}, set: {{ n: 1 }} }} ]"),
    ] {
        let out = validate(&good);
        assert!(out.status.success(), "{good}\n{}", text(&out));
    }
    for (bad, needle) in [
        (format!("{{ {gcs}, content: x, bukcet: S3NTINEL }}"), "bukcet"),
        (
            format!("{{ {gcs}, source_path: S3NTINEL }}"),
            "did you mean 'file_path'",
        ),
        (format!("{{ {gcs}, content: x, region: S3NTINEL }}"), "`gcs`"),
        (format!("{{ {s3}, project: S3NTINEL }}"), "`s3`"),
        (
            format!("{{ {s3}, auth: {{ acess_key_id: S3NTINEL }} }}"),
            "acess_key_id",
        ),
    ] {
        let out = validate(&bad);
        assert!(!out.status.success(), "{bad}\n{}", text(&out));
        assert!(text(&out).contains(needle), "{bad}\n{}", text(&out));
        assert!(!text(&out).contains("S3NTINEL"), "{}", text(&out));
    }
}
