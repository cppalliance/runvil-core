//! Write provider-specific syntax and borrowed values into the upload buffer.

use std::io::{self, Write};

use runvil_types::Error;
use serde::Serialize;

pub(crate) struct Json<'a> {
    bytes: &'a mut Vec<u8>,
    failure: Option<serde_json::Error>,
}

impl<'a> Json<'a> {
    pub(crate) fn new(bytes: &'a mut Vec<u8>) -> Self {
        Self {
            bytes,
            failure: None,
        }
    }

    pub(crate) fn raw(&mut self, syntax: &str) {
        self.bytes.extend_from_slice(syntax.as_bytes());
    }

    pub(crate) fn value<T: Serialize + ?Sized>(&mut self, value: &T) {
        if let Err(error) = serde_json::to_writer(&mut *self.bytes, value) {
            self.failure = Some(error);
        }
    }

    pub(crate) fn string(&mut self, value: &str) {
        self.value(value);
    }

    pub(crate) fn open_string(&mut self) {
        self.bytes.push(b'"');
    }

    pub(crate) fn fragment(&mut self, fragment: &str) {
        escape(self.bytes, fragment.as_bytes());
    }

    pub(crate) fn close_string(&mut self) {
        self.bytes.push(b'"');
    }

    pub(crate) fn quoted_json<T: Serialize + ?Sized>(&mut self, value: &T) {
        self.open_string();
        if let Err(error) = serde_json::to_writer(Quoted(self.bytes), value) {
            self.failure = Some(error);
        }
        self.close_string();
    }

    pub(crate) fn finish(self) -> Result<(), Error> {
        match self.failure {
            None => Ok(()),
            Some(error) => Err(Error::invalid_request("cannot encode request").with_cause(&error)),
        }
    }
}

// Only ASCII bytes require escaping. A writer can split UTF-8 between calls.
fn escape(out: &mut Vec<u8>, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut start = 0;
    for (index, &b) in bytes.iter().enumerate() {
        let short = match b {
            b'"' | b'\\' => b,
            b'\n' => b'n',
            b'\r' => b'r',
            b'\t' => b't',
            8 => b'b',
            12 => b'f',
            0..=31 => 0,
            _ => continue,
        };
        out.extend_from_slice(&bytes[start..index]);
        if short == 0 {
            out.extend_from_slice(b"\\u00");
            out.push(HEX[usize::from(b >> 4)]);
            out.push(HEX[usize::from(b & 15)]);
        } else {
            out.extend_from_slice(&[b'\\', short]);
        }
        start = index + 1;
    }
    out.extend_from_slice(&bytes[start..]);
}

struct Quoted<'a>(&'a mut Vec<u8>);

impl Write for Quoted<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        escape(self.0, bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Count(usize);

impl Write for Count {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn json_len<T: Serialize + ?Sized>(value: &T) -> usize {
    let mut count = Count(0);
    if serde_json::to_writer(&mut count, value).is_err() {
        return usize::MAX;
    }
    count.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragments_and_nested_arguments_match_json_encoding() -> Result<(), Error> {
        let controls: String = (0..=31).map(char::from).collect();
        let text = "雪🦀\"\\";
        let args = serde_json::json!({"value": [text, controls, true, 42]});
        let mut bytes = Vec::new();
        let mut out = Json::new(&mut bytes);
        out.raw("[");
        out.open_string();
        out.fragment(&controls);
        out.fragment("");
        out.fragment(text);
        out.close_string();
        out.raw(",");
        out.quoted_json(&args);
        out.raw("]");
        out.finish()?;
        assert_eq!(json_len(&args), args.to_string().len());
        assert_eq!(
            bytes,
            serde_json::json!([controls + text, args.to_string()])
                .to_string()
                .as_bytes()
        );
        Ok(())
    }
}
