//! Plain data representation of a parsed RFC 3986 URI or relative reference
//! and the error type returned by URL operations.

use std::fmt;

/// One query parameter in a URL's `params` list.
///
/// `value` is `None` when no `=` appeared (for example `?flag`), and
/// `Some("")` when `=` appeared with an empty value (for example `?flag=`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct QueryParam {
    /// Percent-decoded parameter key.
    pub(crate) key: String,
    /// Percent-decoded parameter value, or `None` when no `=` was present.
    pub(crate) value: Option<String>,
}

/// Decoded components of an RFC 3986 URI or relative reference using
/// Boost.URL's 1:1 `segments` + `path_absolute` and `params` model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct UrlParts {
    /// Lowercased ASCII scheme, absent for relative references.
    pub(crate) scheme: Option<String>,
    /// Percent-decoded userinfo before the first `:`.
    pub(crate) username: Option<String>,
    /// Percent-decoded userinfo after the first `:`.
    pub(crate) password: Option<String>,
    /// Percent-decoded reg-name, IPv4, or bracketed IPv6/IPvFuture literal.
    pub(crate) host: Option<String>,
    /// Encode a leading bracket as part of a registered name.
    pub(crate) host_is_reg_name: bool,
    /// TCP/UDP port number (`0..=65535`).
    pub(crate) port: Option<u16>,
    /// `true` when the encoded path starts with `/`.
    pub(crate) path_absolute: bool,
    /// Percent-decoded path segments after stripping any leading `./` or `/./`
    /// syntax shield.
    pub(crate) segments: Vec<String>,
    /// Percent-decoded query parameters (`None` when `?` was absent).
    pub(crate) params: Option<Vec<QueryParam>>,
    /// Percent-decoded fragment (`None` when `#` was absent).
    pub(crate) fragment: Option<String>,
}

/// Why a URL parse, serialize, validate, normalize, canonicalize, deduplicate,
/// or resolve operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UrlError {
    message: String,
}

impl UrlError {
    /// Creates a `UrlError` with `message`.
    #[must_use]
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the concise, model-readable error text.
    #[must_use]
    pub(crate) fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UrlError {}

#[cfg(test)]
mod tests {
    use super::UrlError;

    #[test]
    fn error_displays_its_message() {
        let err = UrlError::new("invalid URL");
        assert_eq!(err.message(), "invalid URL");
        assert_eq!(err.to_string(), "invalid URL");
    }
}
