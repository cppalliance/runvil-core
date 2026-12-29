//! Random bytes for console sessions and OAuth challenges.

use std::fmt::Write as _;

use rand::TryRngCore as _;
use rand::rngs::OsRng;
use runvil_types::{Error, ErrorCode};

pub(crate) fn fill_random(dest: &mut [u8]) -> Result<(), Error> {
    OsRng
        .try_fill_bytes(dest)
        .map_err(|_| Error::from_text(ErrorCode::Io, "could not obtain secure random bytes"))
}

pub(crate) fn session_token() -> Result<String, Error> {
    let mut bytes = [0_u8; 24];
    fill_random(&mut bytes)?;
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}
