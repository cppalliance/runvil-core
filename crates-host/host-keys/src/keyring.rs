//! Native credential adapters for the Runvil service and its config account.

use std::sync::Arc;

use keyring_core::{CredentialStore, Entry, Error as KeyringError};

use crate::mcp::MCP_SECRET_PREFIX;
use crate::store::CONFIG_ACCOUNT;
use crate::{KeyBackend, StorageKind};
use runvil_types::Error;

const SERVICE: &str = "runvil";

fn is_binary_account(account: &str) -> bool {
    account == CONFIG_ACCOUNT || account.starts_with(MCP_SECRET_PREFIX)
}

pub(crate) struct Native(Arc<CredentialStore>);

#[cfg(target_os = "windows")]
pub(crate) fn open() -> Option<(StorageKind, Native)> {
    let store = windows_native_keyring_store::Store::new().ok()?;
    Some((StorageKind::WindowsCredentialManager, Native(store)))
}

#[cfg(target_os = "macos")]
pub(crate) fn open() -> Option<(StorageKind, Native)> {
    let store = apple_native_keyring_store::keychain::Store::new().ok()?;
    Some((StorageKind::MacosKeychain, Native(store)))
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn open() -> Option<(StorageKind, Native)> {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|v| v.is_empty()) {
        return None;
    }
    let store = zbus_secret_service_keyring_store::Store::new().ok()?;
    Some((StorageKind::LinuxSecretService, Native(store)))
}

#[cfg(not(any(target_os = "windows", unix)))]
pub(crate) fn open() -> Option<(StorageKind, Native)> {
    None
}

impl Native {
    fn entry(&self, account: &str) -> Result<Entry, Error> {
        #[cfg(windows)]
        let target = format!("{SERVICE}:{account}");
        #[cfg(windows)]
        let options = std::collections::HashMap::from([("target", target.as_str())]);
        #[cfg(windows)]
        let modifiers = Some(&options);
        #[cfg(not(windows))]
        let modifiers = None;
        self.0
            .build(SERVICE, account, modifiers)
            .map_err(|_| Error::setup("keyring", "could not open the keyring entry"))
    }
}

// Windows password entries store UTF-16. Compressed config and per-server MCP
// secret blobs are already UTF-8/binary payloads, so bypass password encoding.
impl KeyBackend for Native {
    fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, Error> {
        let entry = self.entry(account)?;
        let result = if is_binary_account(account) {
            entry.get_secret()
        } else {
            entry.get_password().map(String::into_bytes)
        };
        match result {
            Ok(bytes) if bytes.is_empty() => Ok(None),
            Ok(bytes) => Ok(Some(bytes)),
            Err(KeyringError::NoEntry) => Ok(None),
            Err(_) => Err(Error::setup("keyring", "could not read the keyring entry")),
        }
    }

    fn set_bytes(&self, account: &str, value: &[u8]) -> Result<(), Error> {
        let entry = self.entry(account)?;
        if is_binary_account(account) {
            entry.set_secret(value)
        } else {
            let text = str::from_utf8(value)
                .map_err(|_| Error::setup("invalid_secret", "expected a UTF-8 credential"))?;
            entry.set_password(text)
        }
        .map_err(|_| Error::setup("keyring", "could not save the keyring entry"))
    }

    fn remove(&self, account: &str) -> Result<bool, Error> {
        match self.entry(account)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(KeyringError::NoEntry) => Ok(false),
            Err(_) => Err(Error::setup(
                "keyring",
                "could not remove the keyring entry",
            )),
        }
    }
}
