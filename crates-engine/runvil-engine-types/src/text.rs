//! Parse text while the deserializer still owns its storage.

use std::fmt;

use serde::de;

/// Apply a parser directly to transient, borrowed or owned UTF-8 input.
pub(crate) struct TextVisitor<F>(pub(crate) F);

impl<T, Error: fmt::Display, F: FnOnce(&str) -> Result<T, Error>> de::Visitor<'_>
    for TextVisitor<F>
{
    type Value = T;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a string")
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<T, E> {
        (self.0)(text).map_err(E::custom)
    }

    fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<T, E> {
        match std::str::from_utf8(bytes) {
            Ok(text) => self.visit_str(text),
            Err(_) => Err(E::invalid_value(de::Unexpected::Bytes(bytes), &self)),
        }
    }
}
