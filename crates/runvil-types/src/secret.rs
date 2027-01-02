//! Credentials with redacted formatting.

use std::fmt;

use crate::Error;

/// A non-empty credential, such as a provider API key.
///
/// Wrap the key when you read it from configuration. Both `Display` and
/// `Debug` print a redaction in place of the key, even when you print an
/// endpoint that contains it. Call [`expose_secret`](Self::expose_secret)
/// to borrow the actual key when setting an authentication header. The
/// returned string prints as plain text. Each clone wipes its own buffer
/// on drop. Copies made by callers remain their responsibility.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(zeroize::Zeroizing<String>);

impl SecretString {
    /// Wraps a credential so it is redacted whenever it is formatted.
    ///
    /// # Errors
    /// Returns [`InvalidValue`](crate::ErrorCode::InvalidValue) with
    /// reason `empty_secret` when `secret` is empty.
    pub fn new(secret: impl Into<String>) -> Result<SecretString, Error> {
        let secret = zeroize::Zeroizing::new(secret.into());
        if secret.is_empty() {
            return Err(Error::setup("empty_secret", "secret must not be empty")
                .with_prose("The secret is empty. Supply a non-empty secret."));
        }
        Ok(SecretString(secret))
    }

    /// Borrows the raw credential, for example to set an authentication header.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[cfg(test)]
mod tests {
    use super::SecretString;
    use crate::{ErrorCode, ErrorFact};

    #[test]
    fn secrets_compare_by_value_but_format_as_redacted() {
        let key = SecretString::new("key").expect("non-empty key");
        assert_eq!(
            key,
            SecretString::new(String::from("key")).expect("same key")
        );
        assert_ne!(key, SecretString::new("other").expect("different key"));
        assert_eq!(key.expose_secret(), "key");
        assert_eq!(
            format!("{key} {key:?}"),
            "<redacted> SecretString(<redacted>)"
        );
        let error = SecretString::new("").expect_err("empty key");
        assert_eq!(error.code, ErrorCode::InvalidValue);
        assert_eq!(error.facts[&ErrorFact::Reason], "empty_secret");
        assert_eq!(error.message, "secret must not be empty");
        assert_eq!(
            error.prose,
            "The secret is empty. Supply a non-empty secret."
        );
    }
}
