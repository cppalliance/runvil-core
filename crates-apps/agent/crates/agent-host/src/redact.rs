//! Secret and credential redaction across plain text and JSON payloads.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::env;
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use serde_json::{Map, Value};

const REDACTED: &str = "[REDACTED]";

const SECRET_PREFIXES: &[&str] = &[
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "AKIA",
    "AIza",
    "BSA",
    "rvk_",
    "rpa_",
    "sk-",
];

const SENSITIVE_KEYS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "api_key",
    "api-key",
    "apikey",
    "gateway_key",
    "provider_key",
    "brave_key",
    "x-api-key",
    "x-subscription-token",
    "access_token",
    "refresh_token",
    "client_secret",
    "bearer_token",
    "secret_key",
    "private_key",
];

const AUTH_SCHEMES: &[&str] = &["bearer ", "basic ", "token ", "apikey "];

/// Scrubs configured secret values, authorization headers, bearer tokens, and
/// recognized API key prefixes from strings and JSON values.
#[derive(Clone, Default)]
pub struct Redactor {
    // Progress and trace observers are installed before live credentials
    // become available. All clones for this run must see additions.
    secrets: Arc<RwLock<Vec<String>>>,
}

impl Redactor {
    /// Builds a redactor seeded with explicit secrets, sorting longest-first
    /// once so longer secrets match before any shorter substrings.
    #[must_use]
    pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
        let mut unique = Vec::new();
        for secret in secrets {
            if !secret.is_empty() && !unique.contains(&secret) {
                unique.push(secret);
            }
        }
        unique.sort_unstable_by_key(|item| Reverse(item.len()));
        Self {
            secrets: Arc::new(RwLock::new(unique)),
        }
    }

    /// Seeds the redactor with the CLI search key and catalog credentials.
    #[must_use]
    pub fn from_env(brave_key: Option<&str>) -> Self {
        Self::from_env_with(brave_key, |name| {
            env::var(name).ok().filter(|val| !val.is_empty())
        })
    }

    pub(crate) fn from_env_with(
        brave_key: Option<&str>,
        read_env: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let mut secrets = Vec::new();
        if let Some(key) = brave_key {
            secrets.push(key.to_owned());
        }
        // Offline diagnostics also need the keys for unselected routes.
        for entry in runvil_host::keys::catalog() {
            if let Some(provider_key) = read_env(&entry.key_env) {
                secrets.push(provider_key);
            }
        }
        Self::new(secrets)
    }

    /// Registers an additional secret value to scrub.
    pub fn add_secret(&mut self, secret: impl Into<String>) {
        let secret = secret.into();
        let mut secrets = self.secrets.write().unwrap_or_else(PoisonError::into_inner);
        if !secret.is_empty() && !secrets.contains(&secret) {
            secrets.push(secret);
            secrets.sort_unstable_by_key(|item| Reverse(item.len()));
        }
    }

    /// Scrubs secrets and credential patterns from `input`, returning a
    /// borrowed slice when `input` contains zero matches.
    #[must_use]
    pub fn redact_str<'a>(&self, input: &'a str) -> Cow<'a, str> {
        let secrets = self.secrets.read().unwrap_or_else(PoisonError::into_inner);
        Self::scrub(input, &secrets)
    }

    /// Drop optional telemetry while the job is registering credentials.
    pub(crate) fn try_redact_str<'a>(&self, input: &'a str) -> Option<Cow<'a, str>> {
        let secrets = self.secrets.try_read().ok()?;
        Some(Self::scrub(input, &secrets))
    }

    fn scrub<'a>(input: &'a str, secrets: &[String]) -> Cow<'a, str> {
        let mut current = Cow::Borrowed(input);
        for secret in secrets {
            if current.contains(secret.as_str()) {
                current = Cow::Owned(current.replace(secret.as_str(), REDACTED));
            }
        }
        let current = scrub_header_scheme(current, "authorization:", AUTH_SCHEMES, false);
        let current = scrub_header_scheme(current, "bearer ", &[], true);
        scrub_prefixed_keys(current)
    }

    /// Recursively scrubs sensitive keys, object keys, and string values in a
    /// JSON value.
    #[must_use]
    pub fn redact_json(&self, value: &Value) -> Value {
        match value {
            Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
            Value::String(text) => Value::String(self.redact_str(text).into_owned()),
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| self.redact_json(item)).collect())
            }
            Value::Object(entries) => {
                let mut redacted = Map::with_capacity(entries.len());
                for (key, val) in entries {
                    let clean_key = self.redact_str(key).into_owned();
                    // Header values may be arrays or structured objects.
                    // Treat the entire value as sensitive independent of shape.
                    let next = if is_sensitive_key(key) && !val.is_null() && val != "" {
                        Value::String(String::from(REDACTED))
                    } else {
                        self.redact_json(val)
                    };
                    redacted.insert(clean_key, next);
                }
                Value::Object(redacted)
            }
        }
    }
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redactor")
            .field(
                "secret_count",
                &self
                    .secrets
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .len(),
            )
            .finish()
    }
}

fn is_sensitive_key(key: &str) -> bool {
    SENSITIVE_KEYS
        .iter()
        .any(|candidate| key.eq_ignore_ascii_case(candidate))
}

fn find_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

fn scrub_header_scheme<'a>(
    input: Cow<'a, str>,
    needle: &str,
    sub_schemes: &[&str],
    skip_already_redacted: bool,
) -> Cow<'a, str> {
    let needle_bytes = needle.as_bytes();
    if find_ascii_case_insensitive(input.as_bytes(), needle_bytes).is_none() {
        return input;
    }

    let text = input.as_ref();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;

    while let Some(rel) = find_ascii_case_insensitive(&bytes[cursor..], needle_bytes) {
        let start = cursor + rel;
        if start > 0 && is_ident_byte(bytes[start - 1]) {
            let after = start + needle_bytes.len();
            out.push_str(&text[cursor..after]);
            cursor = after;
            continue;
        }

        let mut idx = start + needle_bytes.len();
        out.push_str(&text[cursor..idx]);
        idx = copy_horizontal_ws(bytes, idx, &mut out);

        if let Some(scheme) = sub_schemes.iter().find(|scheme| {
            bytes[idx..]
                .get(..scheme.len())
                .is_some_and(|slice| slice.eq_ignore_ascii_case(scheme.as_bytes()))
        }) {
            out.push_str(&text[idx..idx + scheme.len()]);
            idx += scheme.len();
            idx = copy_horizontal_ws(bytes, idx, &mut out);
        }

        if skip_already_redacted && text[idx..].starts_with(REDACTED) {
            out.push_str(REDACTED);
            cursor = idx + REDACTED.len();
            continue;
        }

        let token_start = idx;
        while idx < bytes.len() && is_header_token_byte(bytes[idx]) {
            idx += 1;
        }
        // A literal configuration reference in help names a variable.
        // Actual configured values have already been scrubbed above.
        if bytes.get(idx) == Some(&b'}')
            && let Some(name) = text[token_start..idx].strip_prefix("${env:")
            && !name.is_empty()
            && name.bytes().all(is_ident_byte)
            && !bytes.get(idx + 1).is_some_and(|&b| is_header_token_byte(b))
        {
            out.push_str(&text[token_start..=idx]);
            cursor = idx + 1;
            continue;
        }
        if idx > token_start {
            out.push_str(REDACTED);
        }
        cursor = idx;
    }

    out.push_str(&text[cursor..]);
    Cow::Owned(out)
}

fn copy_horizontal_ws(bytes: &[u8], mut idx: usize, out: &mut String) -> usize {
    while idx < bytes.len() && (bytes[idx] == b' ' || bytes[idx] == b'\t') {
        out.push(bytes[idx] as char);
        idx += 1;
    }
    idx
}

fn scrub_prefixed_keys(input: Cow<'_, str>) -> Cow<'_, str> {
    let text = input.as_ref();
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut cursor = 0;
    let mut idx = 0;

    while idx < bytes.len() {
        let boundary_ok = idx == 0 || !is_ident_byte(bytes[idx - 1]);
        if boundary_ok
            && let Some(prefix) = SECRET_PREFIXES
                .iter()
                .find(|prefix| bytes[idx..].starts_with(prefix.as_bytes()))
        {
            let mut end = idx + prefix.len();
            while end < bytes.len() && is_key_token_byte(bytes[end]) {
                end += 1;
            }
            if end - idx >= 16 {
                let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
                buf.push_str(&text[cursor..idx]);
                buf.push_str(REDACTED);
                cursor = end;
                idx = end;
                continue;
            }
        }
        idx += 1;
    }

    if let Some(mut buf) = out {
        buf.push_str(&text[cursor..]);
        Cow::Owned(buf)
    } else {
        input
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_key_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.'
}

fn is_header_token_byte(b: u8) -> bool {
    b.is_ascii_graphic() && !matches!(b, b'"' | b'\'' | b',' | b';' | b')' | b'}' | b']')
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn help_preserves_literal_header_references_but_not_expanded_values() {
        let redactor = Redactor::default();
        let reference = r#""Authorization":"Bearer ${env:NOTES_TOKEN}""#;
        assert_eq!(redactor.redact_str(reference), reference);
        assert_eq!(
            redactor.redact_str("Bearer resolved-token"),
            "Bearer [REDACTED]"
        );
    }

    #[test]
    fn preview_skips_busy_credentials() {
        let redactor = Redactor::default();
        let _writer = redactor.secrets.write().unwrap();
        assert!(redactor.try_redact_str("secret").is_none());
    }

    #[test]
    fn redacts_exact_secrets_bearer_headers_and_api_key_prefixes() {
        let redactor = Redactor::new([String::from("my-super-secret-provider-token")]);
        assert!(matches!(
            redactor.redact_str("normal text sk-short stays"),
            Cow::Borrowed("normal text sk-short stays")
        ));
        assert_eq!(
            redactor.redact_str("failed with key my-super-secret-provider-token"),
            "failed with key [REDACTED]"
        );
        assert_eq!(
            redactor.redact_str("Authorization: Bearer abc123.xyz789"),
            "Authorization: Bearer [REDACTED]"
        );
        assert_eq!(
            redactor.redact_str("token sk-proj-1234567890abcdef1234567890 leaked"),
            "token [REDACTED] leaked"
        );
        assert_eq!(
            redactor.redact_str("person\u{2019}s key \u{2014} sk-proj-1234567890abcdef1234567890 \u{043f}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442} \u{1f980}"),
            "person\u{2019}s key \u{2014} [REDACTED] \u{043f}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442} \u{1f980}"
        );
        assert_eq!(
            redactor.redact_str("brave key BSA1234567890abcdef1234567890 leaked"),
            "brave key [REDACTED] leaked"
        );
    }

    #[test]
    fn redacts_nested_json_keys_values_and_sensitive_entries() {
        let redactor = Redactor::new([String::from("gw-secret-999")]);
        let input = json!({
            "headers": {
                "Authorization": "Bearer raw-header-secret",
                "x-api-key": "raw-api-key",
                "x-subscription-token": "raw-brave-token",
                "content-type": "application/json"
            },
            "key-gw-secret-999": "saw gw-secret-999 in body",
            "max_tokens": 512
        });

        assert_eq!(
            redactor.redact_json(&input),
            json!({
                "headers": {
                    "Authorization": "[REDACTED]",
                    "x-api-key": "[REDACTED]",
                    "x-subscription-token": "[REDACTED]",
                    "content-type": "application/json"
                },
                "key-[REDACTED]": "saw [REDACTED] in body",
                "max_tokens": 512
            })
        );
    }

    #[test]
    fn observers_share_new_credentials_without_crossing_run_boundaries() {
        let mut current = Redactor::default();
        let observer = current.clone();
        let other = Redactor::default();
        current.add_secret("late-bound-private-key");
        let raw = json!({
            "payload": "late-bound-private-key",
            "headers": {"Authorization": ["opaque-value"], "API-Key": {"raw": "opaque-value"}},
            "brave_key": "opaque-value",
            "gateway_key": "opaque-value",
            "provider_key": "opaque-value",
            "text": "rpa_unconfigured12345678",
        });
        let text = observer.redact_json(&raw).to_string();
        for secret in [
            "opaque-value",
            "late-bound-private-key",
            "rpa_unconfigured12345678",
        ] {
            assert!(!text.contains(secret));
        }
        assert_eq!(
            other.redact_str("late-bound-private-key"),
            "late-bound-private-key"
        );
    }

    #[test]
    fn debug_omits_secret_contents() {
        let redactor = Redactor::new([String::from("top-secret-value")]);
        assert_eq!(format!("{redactor:?}"), "Redactor { secret_count: 1 }");
    }
}
