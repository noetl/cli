//! Live Secret Manager test for `gsm://` credential references.
//!
//! Ignored by default: it needs network access, Application Default
//! Credentials with `roles/secretmanager.secretAccessor` on the secret, and a
//! secret whose value you know.  Run it with:
//!
//! ```text
//! export NOETL_TEST_GSM_REF=gsm://<project>/<secret>
//! read -rs NOETL_TEST_GSM_EXPECT; export NOETL_TEST_GSM_EXPECT   # type the value, not echoed
//! cargo test -p noetl-executor --test gsm_live -- --ignored
//! ```
//!
//! The expected value is read without echo so it never lands on the command
//! line or in shell history, and no assertion ever prints a resolved value
//! (comparisons use `assert!(a == b, "<fixed message>")`, not `assert_eq!`).
//!
//! It resolves the reference through `local_credentials::resolve` (as
//! `NOETL_CREDENTIAL_GSM_LIVE_TEST`), checks the value, checks that a second
//! resolve is served from the in-memory cache (no second fetch), and checks
//! that a reference to a secret that does not exist fails with an error that
//! names the reference but carries no response text.

use noetl_executor::{gsm_credentials, local_credentials};

const ALIAS: &str = "gsm-live-test";
const ALIAS_VAR: &str = "NOETL_CREDENTIAL_GSM_LIVE_TEST";

fn required(var: &str) -> String {
    std::env::var(var)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| {
            panic!(
                "{var} is not set.  This live test needs:\n  \
             NOETL_TEST_GSM_REF     a gsm:// reference to an existing secret\n  \
             NOETL_TEST_GSM_EXPECT  that secret's value (compared after trimming)\n\
             plus Application Default Credentials (`gcloud auth application-default login`) \
             with roles/secretmanager.secretAccessor on the secret.  Example:\n  \
             export NOETL_TEST_GSM_REF=gsm://<project>/<secret>\n  \
             read -rs NOETL_TEST_GSM_EXPECT; export NOETL_TEST_GSM_EXPECT\n  \
             cargo test -p noetl-executor --test gsm_live -- --ignored"
            )
        })
}

#[test]
#[ignore = "live: needs NOETL_TEST_GSM_REF, NOETL_TEST_GSM_EXPECT and Application Default Credentials"]
fn resolves_caches_and_reports_missing_secrets() {
    let reference = required("NOETL_TEST_GSM_REF");
    let expect = required("NOETL_TEST_GSM_EXPECT");
    let parsed =
        gsm_credentials::parse_reference(&reference).expect("NOETL_TEST_GSM_REF must be a valid gsm:// reference");
    assert_eq!(local_credentials::env_var(ALIAS), ALIAS_VAR);
    // Default TTL, so the second resolve can hit the cache.
    std::env::remove_var(gsm_credentials::CACHE_TTL_ENV);

    std::env::set_var(ALIAS_VAR, &reference);
    let before = gsm_credentials::fetch_count();
    let first = local_credentials::resolve(ALIAS).unwrap_or_else(|e| panic!("first resolve failed: {e:#}"));
    // Never `assert_eq!` on secret values: it would print both.
    assert!(
        first == expect.trim(),
        "resolved value differs from NOETL_TEST_GSM_EXPECT (values not shown)"
    );
    assert_eq!(gsm_credentials::fetch_count(), before + 1, "first resolve must fetch");

    let second = local_credentials::resolve(ALIAS).unwrap_or_else(|e| panic!("second resolve failed: {e:#}"));
    assert!(
        second == first,
        "cached value differs from the first resolve (values not shown)"
    );
    assert_eq!(
        gsm_credentials::fetch_count(),
        before + 1,
        "second resolve must be served from the cache"
    );

    let missing_name = format!("noetl-live-test-missing-{}", std::process::id());
    let missing = gsm_credentials::SecretRef::new(parsed.project(), &missing_name, "latest").unwrap();
    std::env::set_var(ALIAS_VAR, missing.to_string());
    let err = local_credentials::resolve(ALIAS).expect_err("a nonexistent secret must fail");
    std::env::remove_var(ALIAS_VAR);
    for text in [format!("{err}"), format!("{err:#}"), format!("{err:?}")] {
        assert!(text.contains(ALIAS), "error must name the alias: {text}");
        assert!(
            text.contains(&missing.to_string()),
            "error must name the reference: {text}"
        );
        // Nothing from the response body: no JSON, no server message.
        assert!(!text.contains('{') && !text.contains('}'), "body leaked: {text}");
        assert!(!text.contains("or has no versions"), "server message leaked: {text}");
    }
}
