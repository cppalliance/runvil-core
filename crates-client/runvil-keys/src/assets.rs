//! Download destinations and the credentials approved for them.

use std::fmt;

use runvil_providers::{BaseUrl, SecretString};
use serde::{Deserialize, Serialize};

use crate::endpoints::parse_base_url;
use crate::{CredentialSource, Error, validate_secret};

pub(crate) fn parse_asset_root(raw: &str) -> Result<BaseUrl, Error> {
    let root = parse_base_url(raw)?;
    if !root.url().starts_with("https://") && !root.is_loopback() {
        return Err(Error::setup(
            "invalid_url",
            "use HTTPS or a loopback URL for the Hub",
        ));
    }
    Ok(root)
}

/// A validated Hub URL and the optional token for that destination.
/// The Host may download public files anonymously when the token is absent.
#[derive(Clone)]
pub struct AssetEndpoint {
    /// Effective Hub root, including any mirror path prefix.
    pub base_url: BaseUrl,
    /// Bearer token for this root only. Never forward it to a redirected origin.
    pub token: Option<SecretString>,
    /// Source of the usable token, or [`CredentialSource::Unset`] for anonymous access.
    pub source: CredentialSource,
    pub(crate) saved_for_other_url: bool,
}

impl fmt::Debug for AssetEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AssetEndpoint")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

// Keep the approved destination with the secret. A settings reset or a URL-only
// edit cannot grant a different server access to the retained token.
#[derive(Serialize, Deserialize)]
struct SavedToken {
    root: String,
    token: String,
}

pub(crate) fn encode_token(root: &str, token: &str) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(&SavedToken {
        root: root.to_owned(),
        token: token.to_owned(),
    })
    .map_err(|_| Error::setup("invalid_secret", "could not encode the Hub credential"))
}

impl AssetEndpoint {
    pub(crate) fn resolve(
        base_url: BaseUrl,
        credential: Option<(String, CredentialSource)>,
        allow_env: bool,
    ) -> Result<Self, Error> {
        let mut endpoint = Self {
            base_url,
            token: None,
            source: CredentialSource::Unset,
            saved_for_other_url: false,
        };
        if let Some((raw, source)) = credential {
            let token = if source == CredentialSource::Env {
                allow_env.then_some(raw)
            } else {
                let saved: SavedToken = serde_json::from_str(&raw).map_err(|_| {
                    Error::setup(
                        "invalid_secret",
                        "invalid Hub credential; reapply the token",
                    )
                })?;
                endpoint.saved_for_other_url = saved.root != endpoint.base_url.url();
                (!endpoint.saved_for_other_url).then_some(saved.token)
            };
            if let Some(token) = token {
                endpoint.token = Some(SecretString::new(validate_secret(&token)?)?);
                endpoint.source = source;
            }
        }
        Ok(endpoint)
    }
}
