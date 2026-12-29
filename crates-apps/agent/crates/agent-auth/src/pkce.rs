//! OAuth 2.0 PKCE (`S256`) session generation and OpenRouter 1-click API key
//! exchange.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Client;
use runvil_host::keys::validate_secret;
use runvil_types::{Error, ErrorCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use url::Url;

use crate::random::fill_random;

pub(crate) const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(15);

/// Active single-use PKCE authorization challenge held in memory while the
/// user approves in the browser.
#[derive(Clone)]
pub(crate) struct PkceSession {
    verifier: String,
    challenge: String,
    state: String,
    token_url: String,
}

impl std::fmt::Debug for PkceSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PkceSession").finish_non_exhaustive()
    }
}

#[derive(Serialize)]
struct OpenRouterKeyExchangeRequest<'a> {
    code: &'a str,
    code_verifier: &'a str,
    code_challenge_method: &'static str,
}

#[derive(Deserialize)]
struct OpenRouterKeyExchangeResponse {
    key: String,
}

impl PkceSession {
    /// Generates a fresh 32-byte `code_verifier`, its `S256` `code_challenge`,
    /// and a 16-byte random `state` nonce.
    pub(crate) fn generate(token_url: String) -> Result<Self, Error> {
        let mut verifier_bytes = [0_u8; 32];
        fill_random(&mut verifier_bytes)?;
        let verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);

        let digest = Sha256::digest(verifier.as_bytes());
        let challenge = URL_SAFE_NO_PAD.encode(digest);

        let mut state_bytes = [0_u8; 16];
        fill_random(&mut state_bytes)?;
        let state = URL_SAFE_NO_PAD.encode(state_bytes);

        Ok(Self {
            verifier,
            challenge,
            state,
            token_url,
        })
    }

    /// Builds the browser authorization URL pointing to `authorize_url` with
    /// `callback_url` (carrying the CSRF `state`), `code_challenge`, and `S256`.
    pub(crate) fn authorize_url(
        &self,
        authorize_url: &str,
        callback_base_url: &str,
    ) -> Result<String, Error> {
        let mut cb = Url::parse(callback_base_url)
            .map_err(|_| Error::setup("invalid_url", "invalid OAuth callback URL"))?;
        cb.query_pairs_mut().append_pair("state", &self.state);

        let mut auth = Url::parse(authorize_url)
            .map_err(|_| Error::setup("invalid_url", "invalid OAuth authorization URL"))?;
        auth.query_pairs_mut()
            .append_pair("callback_url", cb.as_str())
            .append_pair("code_challenge", &self.challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(auth.into())
    }

    /// Verifies `returned_state` in constant time without consuming the session.
    pub(crate) fn matches_state(&self, returned_state: Option<&str>) -> bool {
        let Some(candidate) = returned_state else {
            return false;
        };
        constant_time_str_eq(self.state.as_bytes(), candidate.as_bytes())
    }

    /// Verifies `returned_state` in constant time and exchanges `code` at
    /// `self.token_url` for a newly minted API key.
    pub(crate) async fn exchange(
        &self,
        code: &str,
        returned_state: Option<&str>,
    ) -> Result<String, Error> {
        let trimmed_code = code.trim();
        if trimmed_code.is_empty() {
            return Err(Error::from_text(
                ErrorCode::Rejected,
                "OAuth callback omitted the authorization code",
            ));
        }
        if !self.matches_state(returned_state) {
            return Err(Error::from_text(
                ErrorCode::Rejected,
                "missing or incorrect OAuth state",
            ));
        }

        let client = Client::builder()
            .timeout(EXCHANGE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| {
                Error::from_text(ErrorCode::Transport, "could not create the OAuth client")
            })?;

        let body = OpenRouterKeyExchangeRequest {
            code: trimmed_code,
            code_verifier: &self.verifier,
            code_challenge_method: "S256",
        };

        let response = client
            .post(&self.token_url)
            .json(&body)
            .send()
            .await
            .map_err(|err| {
                let code = if err.is_timeout() {
                    ErrorCode::Timeout
                } else {
                    ErrorCode::Transport
                };
                Error::from_text(code, "could not reach the OAuth token endpoint")
            })?;

        let status = response.status();
        if !status.is_success() {
            return Err(Error::from_text(
                ErrorCode::Rejected,
                format!("OAuth token endpoint returned HTTP {}", status.as_u16()),
            ));
        }

        let parsed: OpenRouterKeyExchangeResponse = response.json().await.map_err(|_| {
            Error::from_text(ErrorCode::MalformedResponse, "invalid OAuth token response")
        })?;

        let validated = validate_secret(&parsed.key)?;
        Ok(validated.to_owned())
    }
}

pub(crate) fn constant_time_str_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len() && bool::from(left.ct_eq(right))
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use sha2::{Digest as _, Sha256};
    use url::Url;

    use super::PkceSession;

    #[test]
    fn pkce_challenge_matches_rfc7636_s256_and_embeds_callback_state() {
        let session = PkceSession::generate(String::from("https://openrouter.ai/api/v1/auth/keys"))
            .expect("pkce session");
        assert!(session.verifier.len() >= 43);
        let expected_challenge =
            URL_SAFE_NO_PAD.encode(Sha256::digest(session.verifier.as_bytes()));
        assert_eq!(session.challenge, expected_challenge);

        let url = session
            .authorize_url(
                "https://openrouter.ai/auth",
                "http://127.0.0.1:54321/oauth/openrouter/callback",
            )
            .expect("authorize url");
        let parsed = Url::parse(&url).expect("parse auth url");
        let pairs: std::collections::BTreeMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            pairs.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(
            pairs.get("code_challenge").map(String::as_str),
            Some(expected_challenge.as_str())
        );
        let cb = Url::parse(pairs.get("callback_url").expect("callback_url")).expect("parse cb");
        let cb_pairs: std::collections::BTreeMap<_, _> = cb.query_pairs().into_owned().collect();
        assert_eq!(
            cb_pairs.get("state").map(String::as_str),
            Some(session.state.as_str())
        );
    }
}
