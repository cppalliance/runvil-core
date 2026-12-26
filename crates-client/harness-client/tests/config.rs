//! Public configuration constructors return universal `runvil_types::Error`, so a
//! Host depending only on `runvil` and `harness-client` can propagate
//! setup errors with `?` without naming `runvil-client`.

use harness_client::{BaseUrl, Dialect, DirectClient};
use runvil_types::{Error, ErrorCode, ErrorFact, SecretString};

fn build_client(url: &str, key: &str) -> Result<DirectClient, Error> {
    DirectClient::with_endpoint(
        "local",
        Dialect::OpenAi,
        url,
        "test",
        SecretString::new(key)?,
    )
}

#[test]
fn invalid_endpoint_and_empty_secret_return_universal_runvil_error() {
    let bad_url = build_client("not-a-url", "tok").expect_err("bad URL fails");
    assert_eq!(bad_url.code, ErrorCode::InvalidValue, "{bad_url:?}");

    let bad_try = BaseUrl::try_from("ftp://example.com").expect_err("non-http fails");
    assert_eq!(bad_try.code, ErrorCode::InvalidValue, "{bad_try:?}");

    let empty_key = build_client("http://127.0.0.1:8080/v1", "").expect_err("empty key fails");
    assert_eq!(empty_key.code, ErrorCode::InvalidValue, "{empty_key:?}");
    assert!(
        empty_key.facts.contains_key(&ErrorFact::Reason) || !empty_key.message.is_empty(),
        "{empty_key:?}"
    );
}

#[test]
fn valid_endpoint_and_secret_preserve_helpers_and_redaction() {
    const SECRET: &str = "ghp_super_secret_token_42";
    let endpoint = BaseUrl::new("http://127.0.0.1:8080/v1").expect("valid");
    assert_eq!(endpoint.url(), "http://127.0.0.1:8080/v1");
    assert!(endpoint.is_loopback());

    let secret = SecretString::new(SECRET).expect("non-empty");
    assert!(!format!("{secret:?}").contains(SECRET));
    assert!(!format!("{secret}").contains(SECRET));

    let client = build_client(endpoint.url(), SECRET).expect("valid client");
    assert!(!format!("{client:?}").contains(SECRET));
}
