//! `auth.kind: google_oidc` and `format: pubsub_push`: tokens signed with
//! locally generated RSA keys, Google's JWKS mocked (no network).

use super::google_oidc::{self, GoogleKeys, GoogleOidcAuth, KeyError, Refused};
use super::*;
use base64::Engine;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::traits::PublicKeyParts;
use std::path::Path;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SA: &str = "push-sa@proj.iam.gserviceaccount.com";

/// A test signing key and its JWKS entry.
struct TestKey {
    kid: String,
    enc: EncodingKey,
    jwk: Value,
}

impl TestKey {
    fn new(kid: &str) -> Self {
        // 1024 bits keeps key generation fast in debug test builds; the
        // verifier does not care about the size.
        let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 1024).expect("generate an RSA key");
        let der = key.to_pkcs1_der().expect("encode the key");
        let b64 = |b: Vec<u8>| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        TestKey {
            kid: kid.to_string(),
            enc: EncodingKey::from_rsa_der(der.as_bytes()),
            jwk: json!({
                "kty": "RSA", "alg": "RS256", "use": "sig", "kid": kid,
                "n": b64(key.n().to_bytes_be()), "e": b64(key.e().to_bytes_be()),
            }),
        }
    }

    fn sign(&self, claims: &Value) -> String {
        let mut h = Header::new(Algorithm::RS256);
        h.kid = Some(self.kid.clone());
        jsonwebtoken::encode(&h, claims, &self.enc).unwrap()
    }
}

/// Two keys shared by every test of this file (generated once).
fn keys() -> &'static (TestKey, TestKey) {
    static KEYS: std::sync::OnceLock<(TestKey, TestKey)> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| (TestKey::new("key-a"), TestKey::new("key-b")))
}

fn jwks(keys: &[&TestKey]) -> Value {
    json!({"keys": keys.iter().map(|k| k.jwk.clone()).collect::<Vec<_>>()})
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn claims(aud: &str) -> Value {
    let t = now();
    json!({
        "iss": "https://accounts.google.com", "aud": aud, "iat": t, "exp": t + 3600,
        "email": SA, "email_verified": true, "sub": "1234567890",
    })
}

fn oidc(audience: Option<&str>) -> GoogleOidcAuth {
    GoogleOidcAuth {
        audience: audience.map(str::to_string),
        service_accounts: vec![SA.to_string()],
    }
}

fn decoding(k: &TestKey) -> jsonwebtoken::DecodingKey {
    let keys = google_oidc::parse_jwks(jwks(&[k]).to_string().as_bytes()).unwrap();
    (*keys[&k.kid]).clone()
}

// ---------------------------------------------------------------------------
// Token checks
// ---------------------------------------------------------------------------

#[test]
fn a_google_token_is_checked_claim_by_claim() {
    let (a, b) = keys();
    let aud = "https://svc.example/hooks/orders";
    let auth = oidc(Some(aud));
    let key = decoding(a);
    let check = |c: &Value| google_oidc::verify(&a.sign(c), &key, &auth, aud, now());
    assert_eq!(check(&claims(aud)), Ok(SA.to_string()));
    let with = |k: &str, v: Value| {
        let mut c = claims(aud);
        c[k] = v;
        c
    };
    // Both issuer spellings, and a case-insensitive email.
    assert!(check(&with("iss", json!("accounts.google.com"))).is_ok());
    assert!(check(&with("email", json!(SA.to_uppercase()))).is_ok());
    assert!(check(&with("email_verified", json!("true"))).is_ok());
    assert_eq!(check(&with("iss", json!("https://evil.example"))), Err("bad_iss"));
    assert_eq!(
        check(&with("aud", json!("https://svc.example/hooks/other"))),
        Err("bad_aud")
    );
    assert_eq!(check(&with("exp", json!(now() - 120))), Err("expired"));
    assert!(check(&with("exp", json!(now() - 30))).is_ok(), "within the clock skew");
    assert_eq!(check(&with("iat", json!(now() + 300))), Err("future_iat"));
    assert!(check(&with("iat", json!(now() + 30))).is_ok(), "within the clock skew");
    assert_eq!(check(&with("nbf", json!(now() + 300))), Err("not_yet_valid"));
    assert_eq!(check(&with("email_verified", json!(false))), Err("email_unverified"));
    assert_eq!(
        check(&with("email", json!("other@proj.iam.gserviceaccount.com"))),
        Err("email_not_allowed")
    );
    let mut c = claims(aud);
    c.as_object_mut().unwrap().remove("email_verified");
    assert_eq!(check(&c), Err("email_unverified"));
    let mut c = claims(aud);
    c.as_object_mut().unwrap().remove("email");
    assert_eq!(check(&c), Err("email_not_allowed"));
    let mut c = claims(aud);
    c.as_object_mut().unwrap().remove("iat");
    assert_eq!(check(&c), Err("malformed"), "iat is required");
    let mut c = claims(aud);
    c.as_object_mut().unwrap().remove("aud");
    assert_eq!(check(&c), Err("bad_aud"));
    // Arrays are refused even when they hold the right value.
    assert_eq!(
        check(&with("aud", json!([aud, "https://other.example"]))),
        Err("malformed")
    );
    assert_eq!(check(&with("aud", json!([aud]))), Err("malformed"));
    assert_eq!(
        check(&with("iss", json!(["https://accounts.google.com"]))),
        Err("malformed")
    );
    // Only `true` and "true" count as verified.
    for v in [json!("True"), json!(1), json!("yes"), Value::Null] {
        assert_eq!(
            check(&with("email_verified", v.clone())),
            Err("email_unverified"),
            "{v}"
        );
    }
    // A token whose signature a front end removed.
    let token = a.sign(&claims(aud));
    let (head, _) = token.rsplit_once('.').unwrap();
    let stripped = format!("{head}.SIGNATURE_REMOVED_BY_GOOGLE");
    assert_eq!(
        google_oidc::verify(&stripped, &key, &auth, aud, now()),
        Err("signature_removed")
    );
    // Signed by another key under the same kid.
    let forged = {
        let mut h = Header::new(Algorithm::RS256);
        h.kid = Some(a.kid.clone());
        jsonwebtoken::encode(&h, &claims(aud), &b.enc).unwrap()
    };
    assert_eq!(
        google_oidc::verify(&forged, &key, &auth, aud, now()),
        Err("bad_signature")
    );
}

async fn keys_server(body: Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/certs"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("cache-control", "public, max-age=19800, must-revalidate")
                .set_body_json(body),
        )
        .mount(&server)
        .await;
    server
}

fn bearer(token: &str) -> axum::http::HeaderMap {
    let mut h = axum::http::HeaderMap::new();
    h.insert(
        axum::http::header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    h
}

#[tokio::test]
async fn the_header_is_checked_before_any_key_is_fetched() {
    let (a, _) = keys();
    let aud = "https://svc.example/hooks/x";
    let auth = oidc(Some(aud));
    // Nothing listens there: a fetch would fail with Unavailable.
    let gk = GoogleKeys::new(Some("http://127.0.0.1:9/certs"));
    let refused = |h: axum::http::HeaderMap| {
        let (gk, auth) = (&gk, &auth);
        async move { google_oidc::authenticate(gk, &h, auth, aud).await.unwrap_err() }
    };
    assert_eq!(
        refused(axum::http::HeaderMap::new()).await,
        Refused::Unauthorized("no_token")
    );
    assert_eq!(refused(bearer("not-a-jwt")).await, Refused::Unauthorized("malformed"));
    let hs = jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        &claims(aud),
        &EncodingKey::from_secret(b"0123456789abcdef"),
    )
    .unwrap();
    assert_eq!(refused(bearer(&hs)).await, Refused::Unauthorized("bad_alg"));
    // `alg: none` (unsigned) is not even a known algorithm.
    let b64 = |v: Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
    let none = format!("{}.{}.", b64(json!({"alg": "none", "kid": "key-a"})), b64(claims(aud)));
    assert_eq!(refused(bearer(&none)).await, Refused::Unauthorized("malformed"));
    let no_kid = jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims(aud), &a.enc).unwrap();
    assert_eq!(refused(bearer(&no_kid)).await, Refused::Unauthorized("no_kid"));
    let long = "a".repeat(9000);
    assert_eq!(refused(bearer(&long)).await, Refused::Unauthorized("malformed"));
    // A well-formed token with no reachable key set: 503.
    assert_eq!(refused(bearer(&a.sign(&claims(aud)))).await, Refused::Unavailable);
}

#[tokio::test]
async fn a_kid_miss_refetches_the_keys_at_most_every_min_refetch() {
    let (a, b) = keys();
    let server = MockServer::start().await;
    // First the set holds key A only, then A and B (Google rotated).
    Mock::given(method("GET"))
        .and(path("/certs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jwks(&[a])))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/certs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jwks(&[a, b])))
        .mount(&server)
        .await;
    let gk = GoogleKeys::new(Some(&format!("{}/certs", server.uri()))).with_min_refetch(Duration::from_millis(300));
    assert_eq!(gk.warm().await, Ok(1));
    assert!(gk.key("key-a").await.is_ok(), "fresh: no fetch");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    // Right after a fetch, a miss does not refetch.
    assert_eq!(gk.key("key-b").await.unwrap_err(), KeyError::Unknown);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    // Later, a kid the cached set lacks refetches once, and finds the new key.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(gk.key("key-b").await.is_ok());
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    // Made-up kids right after do not refetch.
    for i in 0..5 {
        assert_eq!(gk.key(&format!("made-up-{i}")).await.unwrap_err(), KeyError::Unknown);
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_stale_key_answers_while_another_request_refetches() {
    let (a, _) = keys();
    let server = MockServer::start().await;
    // max-age=0 clamps to 60 s; the test makes the set stale by hand instead.
    Mock::given(method("GET"))
        .and(path("/certs"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(jwks(&[a]))
                .set_delay(Duration::from_millis(1500)),
        )
        .mount(&server)
        .await;
    let gk = std::sync::Arc::new(
        GoogleKeys::new(Some(&format!("{}/certs", server.uri()))).with_min_refetch(Duration::from_millis(0)),
    );
    assert_eq!(gk.warm().await, Ok(1));
    gk.expire_for_test();
    // One request refetches (and waits); another gets the stale key at once.
    let slow = tokio::spawn({
        let gk = gk.clone();
        async move { gk.key("key-a").await.is_ok() }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let t = std::time::Instant::now();
    assert!(gk.key("key-a").await.is_ok());
    assert!(t.elapsed() < Duration::from_millis(500), "waited {:?}", t.elapsed());
    assert!(slow.await.unwrap());
}

#[tokio::test]
async fn a_caller_hanging_up_mid_fetch_neither_cancels_nor_repeats_the_fetch() {
    let (a, _) = keys();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/certs"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(jwks(&[a]))
                .set_delay(Duration::from_millis(1000)),
        )
        .mount(&server)
        .await;
    let gk = GoogleKeys::new(Some(&format!("{}/certs", server.uri())));
    // The request is dropped while its fetch is in flight.
    assert!(tokio::time::timeout(Duration::from_millis(200), gk.key("made-up"))
        .await
        .is_err());
    // The fetch goes on: the next miss waits for it instead of starting
    // another, then finds the keys it stored.
    assert_eq!(gk.key("made-up").await.unwrap_err(), KeyError::Unknown);
    assert!(gk.key("key-a").await.is_ok());
    // And a miss right after does not fetch again (30 s limit).
    assert_eq!(gk.key("made-up-2").await.unwrap_err(), KeyError::Unknown);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn an_oversized_jwks_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/certs"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(70 * 1024)))
        .mount(&server)
        .await;
    let gk = GoogleKeys::new(Some(&format!("{}/certs", server.uri())));
    assert!(gk.warm().await.is_err());
    assert_eq!(gk.key("key-a").await.unwrap_err(), KeyError::Unavailable);
}

#[test]
fn a_jwks_keeps_only_rs256_signing_keys() {
    let (a, _) = keys();
    let mut enc = a.jwk.clone();
    enc["use"] = json!("enc");
    enc["kid"] = json!("enc-key");
    let mut ps = a.jwk.clone();
    ps["alg"] = json!("PS256");
    ps["kid"] = json!("ps-key");
    let mut no_alg = a.jwk.clone();
    no_alg.as_object_mut().unwrap().remove("alg");
    no_alg["kid"] = json!("no-alg");
    let doc = json!({"keys": [a.jwk, enc, ps, no_alg, {"kty": "EC", "kid": "ec", "crv": "P-256", "x": "", "y": ""}]});
    let got = google_oidc::parse_jwks(doc.to_string().as_bytes()).unwrap();
    let mut kids: Vec<_> = got.keys().cloned().collect();
    kids.sort();
    assert_eq!(kids, ["key-a", "no-alg"]);
    assert!(google_oidc::parse_jwks(br#"{"keys": []}"#).is_err());
    // At most 32 keys are read.
    let many: Vec<Value> = (0..40)
        .map(|i| {
            let mut k = a.jwk.clone();
            k["kid"] = json!(format!("k{i}"));
            k
        })
        .collect();
    let got = google_oidc::parse_jwks(json!({"keys": many}).to_string().as_bytes()).unwrap();
    assert_eq!(got.len(), 32);
    assert!(got.contains_key("k31") && !got.contains_key("k32"));
    assert_eq!(
        google_oidc::max_age("public, max-age=19800, must-revalidate"),
        Some(Duration::from_secs(19800))
    );
    assert_eq!(google_oidc::max_age("no-cache"), None);
    assert!(google_oidc::parse_jwks(b"nope").is_err());
}

#[test]
fn public_and_jwks_urls_are_checked() {
    assert!(google_oidc::check_public_url("https://svc-abc-uc.a.run.app").is_ok());
    assert!(google_oidc::check_public_url("http://127.0.0.1:8080/").is_ok());
    for bad in [
        "svc.example",
        "ftp://x.example",
        "https://x.example/?a=1",
        "https://u:p@x.example",
    ] {
        assert!(google_oidc::check_public_url(bad).is_err(), "{bad}");
    }
    assert!(google_oidc::check_jwks_url("https://keys.example/certs").is_ok());
    assert!(google_oidc::check_jwks_url("http://127.0.0.1:1234/certs").is_ok());
    assert!(google_oidc::check_jwks_url("http://localhost/certs").is_ok());
    assert!(google_oidc::check_jwks_url("http://keys.example/certs").is_err());
    let auth = oidc(None);
    assert_eq!(
        google_oidc::audience(&auth, Some("https://svc.example/"), "orders/events").as_deref(),
        Some("https://svc.example/hooks/orders/events")
    );
    assert_eq!(google_oidc::audience(&auth, None, "orders/events"), None);
    assert_eq!(
        google_oidc::audience(&oidc(Some("aud-1")), Some("https://svc.example"), "x").as_deref(),
        Some("aud-1")
    );
}

// ---------------------------------------------------------------------------
// Declarations
// ---------------------------------------------------------------------------

fn parse_hook(w: &str) -> Result<webhook::WebhookExpose, String> {
    let doc: serde_yaml::Value = serde_yaml::from_str(w).unwrap();
    webhook::parse("x/y", &doc)
}

#[test]
fn pubsub_and_google_oidc_declarations_are_checked_when_loaded() {
    let auth = format!("auth: {{kind: google_oidc, service_accounts: [{SA}]}}");
    let ok = parse_hook(&format!(
        "{{format: pubsub_push, {auth}, input_schema: {{type: string}}}}"
    ))
    .unwrap();
    assert!(ok.is_pubsub());
    assert_eq!(ok.auth_kind(), "google_oidc");
    let i = ok.idempotency.expect("a pubsub route dedupes by default");
    assert_eq!((i.header, i.ttl_secs, i.replay), (None, 86_400, true));
    let ttl = parse_hook(&format!(
        "{{format: pubsub_push, {auth}, input_schema: {{type: object}}, idempotency: {{ttl_secs: 600}}}}"
    ))
    .unwrap();
    assert_eq!(ttl.idempotency.unwrap().ttl_secs, 600);
    let unwrapped = parse_hook(&format!(
        "{{format: pubsub_push, {auth}, input_schema: {{}}, pubsub: {{wrapper: none, attribute_headers: [Event-Type]}}}}"
    ))
    .unwrap();
    assert_eq!(
        unwrapped.format,
        webhook::BodyFormat::PubsubPush(pubsub::PubsubPush {
            wrapper: pubsub::Wrapper::None,
            attribute_headers: vec!["event-type".into()]
        })
    );
    for (w, want) in [
        (
            format!("{{format: pubsub_push, mode: async, {auth}, input_schema: {{}}}}"),
            "needs mode: sync",
        ),
        (
            format!("{{format: pubsub_push, {auth}, input_schema: {{}}, idempotency: {{header: x-id}}}}"),
            "does not apply to format: pubsub_push",
        ),
        (
            format!("{{format: pubsub_push, {auth}, input_schema: {{}}, idempotency: {{on_conflict: reject}}}}"),
            "on_conflict: reject` does not apply",
        ),
        (
            format!("{{{auth}, input_schema: {{type: object}}, pubsub: {{wrapper: none}}}}"),
            "applies to format: pubsub_push only",
        ),
        (
            format!("{{format: pubsub_push, {auth}, input_schema: {{}}, pubsub: {{attribute_headers: [a]}}}}"),
            "applies to wrapper: none only",
        ),
        (
            format!("{{format: pubsub_push, {auth}, input_schema: {{}}, pubsub: {{wrapper: none, attribute_headers: [authorization]}}}}"),
            "cannot list `authorization`",
        ),
        (format!("{{format: xml, {auth}, input_schema: {{}}}}"), "must be json or pubsub_push"),
        (
            "{auth: {kind: google_oidc}, input_schema: {type: object}}".to_string(),
            "service_accounts` (a list",
        ),
        (
            "{auth: {kind: google_oidc, service_accounts: [not-an-email]}, input_schema: {type: object}}".to_string(),
            "entries must be email addresses",
        ),
        (
            format!("{{auth: {{kind: google_oidc, credential: a_b, service_accounts: [{SA}]}}, input_schema: {{type: object}}}}"),
            "does not apply to kind: google_oidc",
        ),
        (
            "{auth: {kind: bearer, credential: a_b, audience: x}, input_schema: {type: object}}".to_string(),
            "applies to kind: google_oidc only",
        ),
        (
            format!("{{auth: {{kind: google_oidc, service_accounts: [{SA}], audience: 'a b'}}, input_schema: {{type: object}}}}"),
            "without spaces",
        ),
        // A JSON route's schema is still an object, closed at the top.
        (format!("{{{auth}, input_schema: {{type: string}}}}"), "must be object"),
    ] {
        let err = parse_hook(&w).expect_err(&w);
        assert!(err.contains(want), "{w}: {err}");
    }
}

// ---------------------------------------------------------------------------
// Envelopes
// ---------------------------------------------------------------------------

fn b64(s: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(s)
}

fn envelope(id: &str, data: &[u8], attempt: Option<u64>) -> Value {
    let mut e = json!({
        "message": {
            "data": b64(data), "attributes": {"kind": "order"},
            "messageId": id, "message_id": id,
            "publishTime": "2026-12-10T09:13:55.749Z", "publish_time": "2026-12-10T09:13:55.749Z",
        },
        "subscription": "projects/p/subscriptions/orders-push",
    });
    if let Some(n) = attempt {
        e["deliveryAttempt"] = json!(n);
    }
    e
}

#[test]
fn an_envelope_is_decoded_into_typed_fields() {
    let d = pubsub::from_envelope(
        envelope("42", br#"{"order_id": "AB-1"}"#, Some(2))
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    let key = d.key().unwrap();
    assert_eq!(key, "projects/p/subscriptions/orders-push\n42");
    let digest = d.digest_input().to_vec();
    let data = d.data.clone();
    let w = d.into_workload(data);
    assert_eq!(w["message"]["data"], json!({"order_id": "AB-1"}));
    assert_eq!(w["message"]["attributes"], json!({"kind": "order"}));
    assert_eq!(w["message"]["message_id"], "42");
    assert_eq!(w["message"]["publish_time"], "2026-12-10T09:13:55.749Z");
    assert_eq!(w["message"]["delivery_attempt"], 2);
    assert_eq!(w["subscription"], "projects/p/subscriptions/orders-push");
    // A redelivery (another deliveryAttempt) digests the same.
    let again = pubsub::from_envelope(
        envelope("42", br#"{"order_id": "AB-1"}"#, Some(3))
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(again.digest_input(), &digest[..]);
    // Text data stays a string; no data is null; snake_case alone is enough.
    let text = pubsub::from_envelope(envelope("1", b"hello there", None).to_string().as_bytes()).unwrap();
    assert_eq!(text.data, json!("hello there"));
    let bare = json!({"message": {"message_id": "7", "publish_time": "2026-12-10T09:13:55Z"}, "subscription": "projects/p/subscriptions/s"});
    let bare = pubsub::from_envelope(bare.to_string().as_bytes()).unwrap();
    assert_eq!(bare.data, Value::Null);
    let bad = |e: Value, want: &str| {
        let err = pubsub::from_envelope(e.to_string().as_bytes()).unwrap_err();
        assert!(err.contains(want), "{e}: {err}");
    };
    bad(json!([1]), "push envelope");
    bad(json!({"subscription": "projects/p/subscriptions/s"}), "no `message`");
    let mut e = envelope("1", b"x", None);
    e.as_object_mut().unwrap().remove("subscription");
    bad(e, "no `subscription`");
    let mut e = envelope("1", b"x", None);
    e["message"].as_object_mut().unwrap().remove("messageId");
    e["message"].as_object_mut().unwrap().remove("message_id");
    bad(e, "no `messageId`");
    let mut e = envelope("1", b"x", None);
    e["message"]["data"] = json!("%%%");
    bad(e, "not base64");
    let mut e = envelope("1", b"x", None);
    e["message"]["publishTime"] = json!("yesterday");
    bad(e, "RFC 3339");
    let mut e = envelope("1", b"x", None);
    e["message"]["attributes"] = json!({"n": 1});
    bad(e, "values must be strings");
    bad(envelope("1", &[0xff, 0xfe, 0x00], None), "neither JSON nor UTF-8");
    let mut e = envelope("1", b"x", None);
    e["deliveryAttempt"] = json!(0);
    bad(e, "positive integer");
    assert!(pubsub::from_envelope(b"not json").is_err());
}

// ---------------------------------------------------------------------------
// End to end: a Pub/Sub push route behind google_oidc
// ---------------------------------------------------------------------------

/// A pubsub route whose run appends the fields it got to `<dir>/<name>.out`
/// and fails when the data says so.
fn push_playbook(name: &str, route: &str, dir: &Path, extra: &str) -> String {
    let out = dir.join(format!("{name}.out"));
    format!(
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: {name}
  expose:
    webhook:
      path: {route}
      format: pubsub_push
      auth: {{ kind: google_oidc, service_accounts: [ "{SA}" ] }}
      input_schema:
        type: object
        properties:
          order_id: {{ type: string }}
          note: {{ type: string }}
          fail: {{ type: boolean }}
        required: [ order_id ]
{extra}
workflow:
  - step: start
    tool:
      kind: shell
      cmds:
        - "echo '{{{{ workload.message.data.order_id }}}}|{{{{ workload.message.data.note }}}}|{{{{ workload.message.attributes.kind }}}}|{{{{ workload.message.message_id }}}}|{{{{ workload.subscription }}}}' >> {out}; if [ '{{{{ workload.message.data.fail }}}}' = 'True' ] || [ '{{{{ workload.message.data.fail }}}}' = 'true' ]; then exit 3; fi; echo '{{\"ok\": true}}'"
"#,
        out = out.display()
    )
}

fn unwrapped_playbook(dir: &Path) -> String {
    let out = dir.join("raw.out");
    format!(
        r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: raw
  expose:
    webhook:
      path: push/raw
      format: pubsub_push
      pubsub: {{ wrapper: none, attribute_headers: [ kind ] }}
      auth: {{ kind: google_oidc, service_accounts: [ "{SA}" ], audience: raw-audience }}
      input_schema: {{ type: string }}
workflow:
  - step: start
    tool:
      kind: shell
      cmds:
        - "echo '{{{{ workload.message.data }}}}|{{{{ workload.message.attributes.kind }}}}|{{{{ workload.message.message_id }}}}|{{{{ workload.subscription }}}}' >> {out}; echo '{{\"ok\": true}}'"
"#,
        out = out.display()
    )
}

fn lines(dir: &Path, name: &str) -> Vec<String> {
    std::fs::read_to_string(dir.join(format!("{name}.out")))
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn push_cfg(d: &Path, jwks_url: String, public_url: Option<String>) -> ServeConfig {
    ServeConfig {
        playbooks: d.to_path_buf(),
        listen: "127.0.0.1:0".parse().unwrap(),
        mcp: false,
        agents: false,
        token: None,
        callback_origins: vec![],
        max_concurrent: 4,
        verbose: false,
        task_db: None,
        shutdown_grace: Duration::from_secs(DEFAULT_SHUTDOWN_GRACE_SECS),
        strict: false,
        rescan: true,
        webhooks: true,
        allow_unauthenticated_webhooks: false,
        trust_proxy: 0,
        public_url,
        google_jwks_url: Some(jwks_url),
    }
}

async fn serve_on(cfg_of: impl FnOnce(String) -> ServeConfig) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = AppState::new(cfg_of(base.clone()));
    tokio::spawn(async move {
        let app = router(state).into_make_service_with_connect_info::<std::net::SocketAddr>();
        axum::serve(listener, app).await.unwrap();
    });
    base
}

async fn push(
    base: &str,
    route: &str,
    token: Option<&str>,
    headers: &[(&str, &str)],
    body: String,
) -> (StatusCode, String) {
    let mut req = reqwest::Client::new().post(format!("{base}/hooks/{route}")).body(body);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let r = req.send().await.unwrap();
    (r.status(), r.text().await.unwrap())
}

const JSON: [(&str, &str); 1] = [("content-type", "application/json")];

#[tokio::test]
async fn a_pubsub_push_runs_once_per_message_and_maps_outcomes_to_ack_or_nack() {
    let (a, b) = keys();
    let jwks = keys_server(jwks(&[a])).await;
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("orders.yaml"),
        push_playbook("orders", "push/orders", d.path(), ""),
    )
    .unwrap();
    std::fs::write(d.path().join("raw.yaml"), unwrapped_playbook(d.path())).unwrap();
    let jwks_url = format!("{}/certs", jwks.uri());
    let base = serve_on(|base| push_cfg(d.path(), jwks_url, Some(base))).await;
    let aud = format!("{base}/hooks/push/orders");
    let token = a.sign(&claims(&aud));
    let msg = |id: &str, data: &str, attempt| envelope(id, data.as_bytes(), attempt).to_string();

    // Delivered: 204 (an ack), the run got typed, defanged fields.
    let (s, body) = push(
        &base,
        "push/orders",
        Some(&token),
        &JSON,
        msg(
            "m-1",
            r#"{"order_id": "AB-1", "note": "{{ workload.secret }}", "fail": false}"#,
            None,
        ),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        lines(d.path(), "orders"),
        ["AB-1|{ { workload.secret }}|order|m-1|projects/p/subscriptions/orders-push"]
    );
    // Redelivered (another attempt): acked again (200, replayed), no second run.
    let (s, body) = push(
        &base,
        "push/orders",
        Some(&token),
        &JSON,
        msg(
            "m-1",
            r#"{"order_id": "AB-1", "note": "{{ workload.secret }}", "fail": false}"#,
            Some(2),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert_eq!(lines(d.path(), "orders").len(), 1);
    // A failed run: 500 (a nack); its redelivery runs again.
    let failing = r#"{"order_id": "AB-2", "note": "", "fail": true}"#;
    let (s, _) = push(&base, "push/orders", Some(&token), &JSON, msg("m-2", failing, None)).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    let (s, _) = push(&base, "push/orders", Some(&token), &JSON, msg("m-2", failing, Some(2))).await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(lines(d.path(), "orders").len(), 3, "the failed message ran twice");
    // Malformed: 400; data against the schema: 422. Neither runs.
    let (s, _) = push(&base, "push/orders", Some(&token), &JSON, r#"{"message": {}}"#.into()).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, _) = push(&base, "push/orders", Some(&token), &JSON, "{".into()).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, body) = push(
        &base,
        "push/orders",
        Some(&token),
        &JSON,
        msg("m-3", r#"{"note": "no id"}"#, None),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body.contains("$: missing required key `order_id`") || body.contains("order_id"),
        "{body}"
    );
    let (s, _) = push(
        &base,
        "push/orders",
        Some(&token),
        &[("content-type", "text/plain")],
        msg("m-4", r#"{"order_id": "x"}"#, None),
    )
    .await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(lines(d.path(), "orders").len(), 3);

    // Auth: no token, another audience, another key, another account: 401.
    let ok_body = msg("m-5", r#"{"order_id": "AB-5"}"#, None);
    let (s, _) = push(&base, "push/orders", None, &JSON, ok_body.clone()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let other_aud = a.sign(&claims(&format!("{base}/hooks/push/raw")));
    let (s, _) = push(&base, "push/orders", Some(&other_aud), &JSON, ok_body.clone()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let unknown_key = b.sign(&claims(&aud));
    let (s, _) = push(&base, "push/orders", Some(&unknown_key), &JSON, ok_body.clone()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let mut c = claims(&aud);
    c["email"] = json!("someone@else.iam.gserviceaccount.com");
    let (s, _) = push(&base, "push/orders", Some(&a.sign(&c)), &JSON, ok_body.clone()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(lines(d.path(), "orders").len(), 3, "nothing ran without auth");

    // Unwrapped: the body is the data, metadata and listed attributes from headers.
    let raw_token = a.sign(&claims("raw-audience"));
    let headers = [
        ("x-goog-pubsub-message-id", "r-1"),
        ("x-goog-pubsub-subscription-name", "projects/p/subscriptions/raw"),
        ("x-goog-pubsub-publish-time", "2026-12-10T09:13:55.749Z"),
        ("kind", "created"),
        ("other-header", "ignored"),
    ];
    let (s, body) = push(&base, "push/raw", Some(&raw_token), &headers, "plain {{ text }}".into()).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        lines(d.path(), "raw"),
        ["plain { { text }}|created|r-1|projects/p/subscriptions/raw"]
    );
    let (s, _) = push(&base, "push/raw", Some(&raw_token), &headers, "plain {{ text }}".into()).await;
    assert_eq!(s, StatusCode::OK, "a redelivery is replayed");
    assert_eq!(lines(d.path(), "raw").len(), 1);
    let (s, _) = push(
        &base,
        "push/raw",
        Some(&raw_token),
        &[("x-goog-pubsub-publish-time", "soon")],
        "x".into(),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_google_oidc_route_without_an_audience_needs_public_url() {
    let (a, _) = keys();
    let jwks = keys_server(jwks(&[a])).await;
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("orders.yaml"),
        push_playbook("orders", "push/orders", d.path(), ""),
    )
    .unwrap();
    let cat = scan(d.path());
    let (_, w) = cat.webhook("push/orders").unwrap();
    let ex = webhook::Exposure {
        loopback: true,
        allow_unauthenticated: false,
        has_token: false,
        has_public_url: false,
    };
    assert!(ex.refusal(w).unwrap().contains("--public-url"));
    assert_eq!(check_webhooks(&cat, &ex, None, false).await.unwrap(), 1);
    let jwks_url = format!("{}/certs", jwks.uri());
    let base = serve_on(|_| push_cfg(d.path(), jwks_url, None)).await;
    let token = a.sign(&claims(&format!("{base}/hooks/push/orders")));
    let (s, _) = push(
        &base,
        "push/orders",
        Some(&token),
        &JSON,
        envelope("1", br#"{"order_id": "x"}"#, None).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn google_oidc_answers_503_while_the_keys_cannot_be_fetched() {
    let (a, _) = keys();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/certs"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("orders.yaml"),
        push_playbook("orders", "push/orders", d.path(), ""),
    )
    .unwrap();
    let jwks_url = format!("{}/certs", server.uri());
    let base = serve_on(|base| push_cfg(d.path(), jwks_url, Some(base))).await;
    let token = a.sign(&claims(&format!("{base}/hooks/push/orders")));
    let (s, _) = push(
        &base,
        "push/orders",
        Some(&token),
        &JSON,
        envelope("1", br#"{"order_id": "x"}"#, None).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    assert!(lines(d.path(), "orders").is_empty());
}

#[test]
fn the_pubsub_example_loads() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/pubsub");
    let cat = scan(&dir);
    assert!(cat.problems.is_empty(), "{} problem(s)", cat.problems.len());
    let (_, w) = cat.webhook("orders/events").expect("the example route");
    assert!(w.is_pubsub());
    assert_eq!(w.auth_kind(), "google_oidc");
}
