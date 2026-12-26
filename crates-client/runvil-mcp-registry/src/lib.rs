//! Read-only client for searching the official MCP Registry (`v0.1`).
//!
//! Only sends the search query, version filter, page limit, and optional opaque
//! cursor to the fixed Registry origin. Never sends credentials, local settings,
//! or console tokens, and never follows redirects.
//!
//! ## Invariants
//!
//! - Fixed HTTPS origin by default; redirects are disabled.
//! - Response bodies, timeouts, queries, cursors, and string fields are bounded.
//! - Malformed, inactive, or non-latest rows are isolated and counted in `skipped`
//!   instead of failing the entire page.
//! - Returned metadata is untrusted catalog text for display and draft prefill only.

use std::fmt;
use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use url::Url;

const DEFAULT_ORIGIN: &str = "https://registry.modelcontextprotocol.io";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_QUERY_CHARS: usize = 128;
const MAX_CURSOR_CHARS: usize = 512;
const DEFAULT_LIMIT: u8 = 10;
const MAX_LIMIT: u8 = 50;
const MAX_FIELD_CHARS: usize = 512;
const MAX_CHOICES: usize = 16;
const MAX_INPUTS: usize = 32;

/// Failures produced when querying or decoding the MCP Registry.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RegistryError {
    /// Query or pagination input failed local validation.
    #[error("invalid registry query: {reason}")]
    InvalidQuery {
        /// Human-readable validation message.
        reason: &'static str,
    },
    /// Registry rate-limited requests (HTTP 429).
    #[error("MCP Registry rate limited the request; retry shortly")]
    RateLimited,
    /// Network, timeout, TLS, redirect, or non-success HTTP failure.
    #[error("MCP Registry unavailable: {message}")]
    Unavailable {
        /// Sanitized transport or status message.
        message: String,
    },
    /// Response body exceeded the safety size cap.
    #[error("MCP Registry response exceeded size limit")]
    ResponseTooLarge,
    /// Response body was not valid Registry JSON.
    #[error("MCP Registry returned an invalid response")]
    InvalidResponse,
}

impl RegistryError {
    /// Returns `true` when the Registry returned HTTP 429.
    #[must_use]
    pub const fn is_rate_limited(&self) -> bool {
        matches!(self, Self::RateLimited)
    }

    /// Returns `true` when retrying the same search may succeed later.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::RateLimited | Self::Unavailable { .. })
    }
}

/// One page of active latest MCP Registry listings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchPage {
    /// Valid active latest server entries on this page.
    pub entries: Vec<RegistryEntry>,
    /// Opaque pagination cursor for the next page, when available.
    pub next_cursor: Option<String>,
    /// Count of entries skipped as malformed, inactive, or not latest.
    pub skipped: usize,
}

/// Display metadata and transport options for one Registry server listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RegistryEntry {
    /// Full publisher-qualified Registry identifier (for example `ai.example/tool`).
    pub name: String,
    /// Optional human-friendly title.
    pub title: Option<String>,
    /// Bounded server description.
    pub description: String,
    /// Listing version string.
    pub version: String,
    /// Optional validated HTTP(S) website URL.
    pub website_url: Option<String>,
    /// Optional validated HTTP(S) source repository URL.
    pub repository_url: Option<String>,
    /// Remote endpoints and package definitions offered by this listing.
    pub choices: Vec<TransportChoice>,
}

/// One selectable transport or package inside a Registry listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransportChoice {
    /// Remote Streamable HTTP (or labeled unsupported legacy) endpoint.
    Remote {
        /// Endpoint URL (may include `{var}` placeholders).
        url: String,
        /// Declared header inputs.
        headers: Vec<InputField>,
        /// Present when the endpoint uses an unsupported transport or ambiguous template.
        #[serde(skip_serializing_if = "Option::is_none")]
        unsupported_reason: Option<String>,
    },
    /// Package-distributed server (typically stdio).
    Package {
        /// Package registry kind (`npm`, `pypi`, `oci`, `nuget`, `mcpb`, etc.).
        registry_type: String,
        /// Package identifier and scope.
        identifier: String,
        /// Package version string.
        version: String,
        /// Optional runtime hint from the Registry (`npx`, `uvx`, etc.).
        #[serde(skip_serializing_if = "Option::is_none")]
        runtime_hint: Option<String>,
        /// Unambiguous executable name when safely mappable.
        #[serde(skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        /// Unambiguous literal argument list.
        args: Vec<String>,
        /// Declared environment variable inputs.
        env: Vec<InputField>,
        /// Present when launching requires manual steps or an unsupported package kind.
        #[serde(skip_serializing_if = "Option::is_none")]
        unsupported_reason: Option<String>,
    },
    /// Unrecognized or malformed transport entry preserved as a labeled warning.
    Unsupported {
        /// Transport or package type name.
        label: String,
        /// Reason it cannot be prefilled automatically.
        reason: String,
    },
}

/// Declared header or environment variable input from a Registry listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InputField {
    /// Header name or environment variable name.
    pub name: String,
    /// Optional bounded description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether the listing marks this input as required.
    pub is_required: bool,
    /// Whether the listing marks this input as secret.
    pub is_secret: bool,
    /// Non-secret default value, if provided by the listing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    /// Optional allowed values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
}

/// Read-only HTTP client targeting the official MCP Registry `v0.1` API.
#[derive(Clone)]
pub struct RegistryClient {
    http: Client,
    origin: Url,
    limit: u8,
}

impl fmt::Debug for RegistryClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistryClient")
            .field("origin", &self.origin.as_str())
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

impl RegistryClient {
    /// Builds a client targeting `https://registry.modelcontextprotocol.io`.
    ///
    /// # Errors
    /// Returns [`RegistryError::Unavailable`] if the HTTP client cannot be created.
    pub fn new() -> Result<Self, RegistryError> {
        let origin = Url::parse(DEFAULT_ORIGIN).map_err(|_| RegistryError::InvalidQuery {
            reason: "invalid default registry origin",
        })?;
        Self::with_origin(origin)
    }

    /// Builds a client targeting an explicit HTTP(S) origin (intended for loopback fixtures).
    ///
    /// # Errors
    /// Returns [`RegistryError::InvalidQuery`] for non-HTTP(S) origins or origins
    /// with credentials, query strings, or fragments, or [`RegistryError::Unavailable`]
    /// if the HTTP client cannot be created.
    pub fn with_origin(origin: Url) -> Result<Self, RegistryError> {
        if !matches!(origin.scheme(), "http" | "https")
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.query().is_some()
            || origin.fragment().is_some()
        {
            return Err(RegistryError::InvalidQuery {
                reason: "registry origin must be an HTTP(S) origin without credentials, query, or fragment",
            });
        }
        let http = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| RegistryError::Unavailable {
                message: "could not initialize registry HTTP client".to_owned(),
            })?;
        Ok(Self {
            http,
            origin,
            limit: DEFAULT_LIMIT,
        })
    }

    /// Sets the per-page limit (clamped to 1..=50).
    #[must_use]
    pub const fn with_limit(mut self, limit: u8) -> Self {
        self.limit = if limit == 0 {
            1
        } else if limit > MAX_LIMIT {
            MAX_LIMIT
        } else {
            limit
        };
        self
    }

    /// Searches active latest listings matching `query`.
    ///
    /// # Errors
    /// Returns [`RegistryError`] for invalid input, rate limits, transport errors,
    /// oversized bodies, or malformed JSON responses.
    pub async fn search(
        &self,
        query: &str,
        cursor: Option<&str>,
    ) -> Result<SearchPage, RegistryError> {
        let trimmed = query.trim();
        if trimmed.chars().count() > MAX_QUERY_CHARS || trimmed.chars().any(char::is_control) {
            return Err(RegistryError::InvalidQuery {
                reason: "search query must be at most 128 characters without control characters",
            });
        }
        let clean_cursor = match cursor.map(str::trim).filter(|s| !s.is_empty()) {
            Some(c) if c.chars().count() > MAX_CURSOR_CHARS || c.chars().any(char::is_control) => {
                return Err(RegistryError::InvalidQuery {
                    reason: "pagination cursor is invalid",
                });
            }
            other => other,
        };
        let mut endpoint =
            self.origin
                .join("/v0.1/servers")
                .map_err(|_| RegistryError::InvalidQuery {
                    reason: "invalid registry endpoint path",
                })?;
        {
            let mut pairs = endpoint.query_pairs_mut();
            if !trimmed.is_empty() {
                pairs.append_pair("search", trimmed);
            }
            pairs.append_pair("version", "latest");
            pairs.append_pair("limit", &self.limit.to_string());
            if let Some(c) = clean_cursor {
                pairs.append_pair("cursor", c);
            }
        }
        let mut response = self
            .http
            .get(endpoint)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|err| RegistryError::Unavailable {
                message: err.without_url().to_string(),
            })?;
        let status = response.status();
        if status.as_u16() == 429 {
            return Err(RegistryError::RateLimited);
        }
        if !status.is_success() {
            return Err(RegistryError::Unavailable {
                message: format!("registry returned HTTP {}", status.as_u16()),
            });
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
        {
            return Err(RegistryError::ResponseTooLarge);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) =
            response
                .chunk()
                .await
                .map_err(|err| RegistryError::Unavailable {
                    message: err.without_url().to_string(),
                })?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(RegistryError::ResponseTooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        decode_page(&bytes)
    }
}

#[derive(Deserialize)]
struct RawPage {
    #[serde(default)]
    servers: Vec<Value>,
    #[serde(default)]
    metadata: Option<RawMeta>,
}

#[derive(Deserialize)]
struct RawMeta {
    #[serde(rename = "nextCursor")]
    next_cursor: Option<String>,
}

fn decode_page(bytes: &[u8]) -> Result<SearchPage, RegistryError> {
    let raw: RawPage = serde_json::from_slice(bytes).map_err(|_| RegistryError::InvalidResponse)?;
    let mut entries = Vec::new();
    let mut skipped = 0;
    for item in raw.servers {
        match parse_entry(&item) {
            Some(entry) => entries.push(entry),
            None => skipped += 1,
        }
    }
    let next_cursor = raw.metadata.and_then(|meta| meta.next_cursor).filter(|c| {
        !c.is_empty() && c.chars().count() <= MAX_CURSOR_CHARS && !c.chars().any(char::is_control)
    });
    Ok(SearchPage {
        entries,
        next_cursor,
        skipped,
    })
}

fn parse_entry(item: &Value) -> Option<RegistryEntry> {
    if let Some(official) = item
        .get("_meta")
        .and_then(|m| m.get("io.modelcontextprotocol.registry/official"))
    {
        if let Some(status) = official.get("status").and_then(Value::as_str)
            && !status.eq_ignore_ascii_case("active")
        {
            return None;
        }
        if official.get("isLatest").and_then(Value::as_bool) == Some(false) {
            return None;
        }
    }
    let server = item.get("server")?.as_object()?;
    let name = clean_required(server.get("name"), MAX_FIELD_CHARS)?;
    let version = clean_required(server.get("version"), 128)?;
    let title = clean_optional(server.get("title"), MAX_FIELD_CHARS);
    let description =
        clean_optional(server.get("description"), MAX_FIELD_CHARS).unwrap_or_default();
    let website_url = server
        .get("websiteUrl")
        .and_then(Value::as_str)
        .and_then(clean_link);
    let repository_url = server
        .get("repository")
        .and_then(|r| r.get("url"))
        .and_then(Value::as_str)
        .and_then(clean_link);

    let mut choices = Vec::new();
    if let Some(remotes) = server.get("remotes").and_then(Value::as_array) {
        for remote in remotes.iter().take(MAX_CHOICES) {
            choices.push(parse_remote(remote));
        }
    }
    if let Some(packages) = server.get("packages").and_then(Value::as_array) {
        for pkg in packages
            .iter()
            .take(MAX_CHOICES.saturating_sub(choices.len()))
        {
            choices.push(parse_package(pkg));
        }
    }
    Some(RegistryEntry {
        name,
        title,
        description,
        version,
        website_url,
        repository_url,
        choices,
    })
}

fn parse_remote(remote: &Value) -> TransportChoice {
    let Some(obj) = remote.as_object() else {
        return TransportChoice::Unsupported {
            label: "remote".into(),
            reason: "malformed remote endpoint entry".into(),
        };
    };
    let kind = clean_optional(obj.get("type"), 64).unwrap_or_else(|| "unknown".into());
    let Some(url) = clean_required(obj.get("url"), MAX_FIELD_CHARS) else {
        return TransportChoice::Unsupported {
            label: kind,
            reason: "remote endpoint is missing a URL".into(),
        };
    };
    let headers = parse_inputs(obj.get("headers"));
    let mut unsupported_reason = None;
    if !kind.eq_ignore_ascii_case("streamable-http") && !kind.eq_ignore_ascii_case("http") {
        unsupported_reason = Some(format!(
            "transport `{kind}` is not supported; review manually"
        ));
    } else if url.contains('{') || url.contains('}') {
        unsupported_reason =
            Some("URL contains template placeholders that must be completed manually".into());
    }
    TransportChoice::Remote {
        url,
        headers,
        unsupported_reason,
    }
}

fn parse_package(pkg: &Value) -> TransportChoice {
    let Some(obj) = pkg.as_object() else {
        return TransportChoice::Unsupported {
            label: "package".into(),
            reason: "malformed package entry".into(),
        };
    };
    let registry_type =
        clean_optional(obj.get("registryType"), 64).unwrap_or_else(|| "unknown".into());
    let Some(identifier) = clean_required(obj.get("identifier"), MAX_FIELD_CHARS) else {
        return TransportChoice::Unsupported {
            label: registry_type,
            reason: "package is missing an identifier".into(),
        };
    };
    let version = clean_optional(obj.get("version"), 128).unwrap_or_default();
    let runtime_hint = clean_optional(obj.get("runtimeHint"), 64);
    let transport_type = obj
        .get("transport")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str);
    let env = parse_inputs(obj.get("environmentVariables"));
    let pkg_args = parse_static_args(obj.get("packageArguments"));
    let runtime_args = parse_static_args(obj.get("runtimeArguments"));
    let has_dynamic_args = has_non_literal_args(obj.get("packageArguments"))
        || has_non_literal_args(obj.get("runtimeArguments"));

    let (command, args, unsupported_reason) = if transport_type
        .is_some_and(|t| !t.eq_ignore_ascii_case("stdio"))
    {
        (
            None,
            Vec::new(),
            Some("package does not use stdio transport".into()),
        )
    } else if has_dynamic_args {
        (
            None,
            Vec::new(),
            Some("package defines templated arguments that require manual completion".into()),
        )
    } else {
        match registry_type.to_ascii_lowercase().as_str() {
            "npm" => {
                let spec = if version.is_empty() {
                    identifier.clone()
                } else {
                    format!("{identifier}@{version}")
                };
                let mut args = runtime_args;
                args.push("-y".into());
                args.push(spec);
                args.extend(pkg_args);
                (
                    Some("npx".into()),
                    args,
                    Some("npm package requires a direct npx executable path on Windows and explicit review before enabling".into()),
                )
            }
            "pypi" => {
                let spec = if version.is_empty() {
                    identifier.clone()
                } else {
                    format!("{identifier}=={version}")
                };
                let mut args = runtime_args;
                args.push(spec);
                args.extend(pkg_args);
                (
                    Some("uvx".into()),
                    args,
                    Some("Python package requires uvx installed locally and explicit review before enabling".into()),
                )
            }
            other => (
                None,
                Vec::new(),
                Some(format!(
                    "package type `{other}` requires manual local setup"
                )),
            ),
        }
    };
    TransportChoice::Package {
        registry_type,
        identifier,
        version,
        runtime_hint,
        command,
        args,
        env,
        unsupported_reason,
    }
}

fn parse_inputs(value: Option<&Value>) -> Vec<InputField> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .take(MAX_INPUTS)
        .filter_map(|item| {
            let obj = item.as_object()?;
            let name = clean_required(obj.get("name"), 128)?;
            let is_secret = obj
                .get("isSecret")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let default_value = if is_secret {
                None
            } else {
                clean_optional(obj.get("default"), 256)
            };
            let choices = obj
                .get("choices")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .take(16)
                .filter_map(|v| clean_optional(Some(v), 128))
                .collect();
            Some(InputField {
                name,
                description: clean_optional(obj.get("description"), MAX_FIELD_CHARS),
                is_required: obj
                    .get("isRequired")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                is_secret,
                default_value,
                choices,
            })
        })
        .collect()
}

fn parse_static_args(value: Option<&Value>) -> Vec<String> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .take(MAX_INPUTS)
        .filter_map(|item| {
            let obj = item.as_object()?;
            let kind = obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("positional");
            if kind != "positional" {
                return None;
            }
            clean_optional(obj.get("value"), 256)
        })
        .collect()
}

fn has_non_literal_args(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|item| {
            let Some(obj) = item.as_object() else {
                return true;
            };
            let kind = obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("positional");
            kind != "positional" || obj.get("value").and_then(Value::as_str).is_none()
        })
}

fn clean_required(value: Option<&Value>, max_chars: usize) -> Option<String> {
    let text = value?.as_str()?.trim();
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    Some(truncate_chars(text, max_chars))
}

fn clean_optional(value: Option<&Value>, max_chars: usize) -> Option<String> {
    let text = value?.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let filtered: String = text
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .collect();
    let trimmed = filtered.trim();
    (!trimmed.is_empty()).then(|| truncate_chars(trimmed, max_chars))
}

fn clean_link(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(parsed.to_string())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;

    async fn serve_once(
        status: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> (Url, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let status = status.to_owned();
        let content_type = content_type.to_owned();
        let task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            req
        });
        (Url::parse(&format!("http://{addr}")).unwrap(), task)
    }

    #[tokio::test]
    async fn parses_mixed_schemas_skips_inactive_and_sends_only_search_params() {
        let payload = serde_json::json!({
            "servers": [
                {
                    "server": {
                        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json",
                        "name": "ai.example/remote",
                        "description": "Remote <script>alert(1)</script>",
                        "version": "1.2.0",
                        "remotes": [
                            { "type": "streamable-http", "url": "https://api.example.test/mcp", "headers": [{"name": "Authorization", "isRequired": true, "isSecret": true, "default": "never-leak"}] },
                            { "type": "sse", "url": "https://legacy.example.test/sse" }
                        ]
                    },
                    "_meta": { "io.modelcontextprotocol.registry/official": { "status": "active", "isLatest": true } }
                },
                {
                    "server": {
                        "$schema": "https://static.modelcontextprotocol.io/schemas/2025-09-29/server.schema.json",
                        "name": "ai.example/local",
                        "version": "0.4.0",
                        "packages": [{
                            "registryType": "npm",
                            "identifier": "@example/mcp",
                            "version": "0.4.0",
                            "transport": { "type": "stdio" },
                            "environmentVariables": [{"name": "API_TOKEN", "isRequired": true, "isSecret": true}]
                        }]
                    },
                    "_meta": { "io.modelcontextprotocol.registry/official": { "status": "active", "isLatest": true } }
                },
                {
                    "server": { "name": "ai.example/deprecated", "version": "0.1.0" },
                    "_meta": { "io.modelcontextprotocol.registry/official": { "status": "deprecated", "isLatest": true } }
                },
                { "bad": true }
            ],
            "metadata": { "nextCursor": "next-1" }
        });
        let (origin, task) = serve_once(
            "200 OK",
            "application/json",
            payload.to_string().into_bytes(),
        )
        .await;
        let client = RegistryClient::with_origin(origin).unwrap().with_limit(10);
        let page = client.search("github", Some("cur-0")).await.unwrap();
        let req = task.await.unwrap();
        assert!(req.starts_with(
            "GET /v0.1/servers?search=github&version=latest&limit=10&cursor=cur-0 HTTP/1.1"
        ));
        assert!(!req.to_ascii_lowercase().contains("authorization:"));
        assert_eq!(page.entries.len(), 2);
        assert_eq!(page.skipped, 2);
        assert_eq!(page.next_cursor.as_deref(), Some("next-1"));
        match &page.entries[0].choices[0] {
            TransportChoice::Remote {
                headers,
                unsupported_reason,
                ..
            } => {
                assert!(unsupported_reason.is_none());
                assert!(headers[0].is_secret);
                assert!(headers[0].default_value.is_none());
            }
            _ => panic!("expected remote"),
        }
        match &page.entries[0].choices[1] {
            TransportChoice::Remote {
                unsupported_reason, ..
            } => assert!(unsupported_reason.is_some()),
            _ => panic!("expected unsupported sse remote"),
        }
        match &page.entries[1].choices[0] {
            TransportChoice::Package {
                command, args, env, ..
            } => {
                assert_eq!(command.as_deref(), Some("npx"));
                assert_eq!(args, &["-y", "@example/mcp@0.4.0"]);
                assert_eq!(env[0].name, "API_TOKEN");
            }
            _ => panic!("expected package"),
        }
    }

    #[tokio::test]
    async fn handles_rate_limit_oversized_and_malformed_responses() {
        let (origin, task) =
            serve_once("429 Too Many Requests", "application/json", b"{}".to_vec()).await;
        let err = RegistryClient::with_origin(origin)
            .unwrap()
            .search("x", None)
            .await
            .unwrap_err();
        assert!(err.is_rate_limited());
        task.await.unwrap();

        let (origin, task) = serve_once(
            "200 OK",
            "application/json",
            vec![b' '; MAX_RESPONSE_BYTES + 1],
        )
        .await;
        let err = RegistryClient::with_origin(origin)
            .unwrap()
            .search("x", None)
            .await
            .unwrap_err();
        assert!(matches!(err, RegistryError::ResponseTooLarge));
        let _ = task.await;

        let (origin, task) = serve_once("200 OK", "application/json", b"{not-json".to_vec()).await;
        let err = RegistryClient::with_origin(origin)
            .unwrap()
            .search("x", None)
            .await
            .unwrap_err();
        assert!(matches!(err, RegistryError::InvalidResponse));
        task.await.unwrap();
    }
}
