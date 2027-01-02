//! File-backed AES-256-GCM credentials for machines without a native keyring.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use rand::TryRngCore as _;
use rand::rngs::OsRng;
use runvil_types::{Error, ErrorCode, ErrorFact, with_fact};
use serde::{Deserialize, Serialize};

use crate::KeyBackend;

const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;
const FORMAT_VERSION: u32 = 1;
const KEY_FILE_NAME: &str = "credentials.key";
const VAULT_FILE_NAME: &str = "credentials.vault.toml";
const HEADER: &str = "# Runvil encrypted credentials vault (AES-256-GCM).\n\
    # Managed by `runvil auth`; editing sealed entries invalidates their authentication tag.\n";

/// Encrypted records and their separate master key in a private directory.
pub(crate) struct Vault {
    dir: PathBuf,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct VaultDocument {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    key: Vec<SealedRecord>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SealedRecord {
    account: String,
    version: u32,
    nonce: String,
    sealed: String,
}

impl KeyBackend for Vault {
    fn get_bytes(&self, account: &str) -> Result<Option<Vec<u8>>, Error> {
        let doc = self.read_document()?;
        let Some(record) = doc.key.iter().rev().find(|item| item.account == account) else {
            return Ok(None);
        };
        let key = self.read_key()?.ok_or_else(missing_key)?;
        record.open(&key).map(Some)
    }

    fn set_bytes(&self, account: &str, value: &[u8]) -> Result<(), Error> {
        ensure_private_dir(&self.dir)?;
        let mut doc = self.read_document()?;
        let key = match self.read_key()? {
            Some(key) => key,
            None if doc.key.is_empty() => self.create_key()?,
            None => return Err(missing_key()),
        };
        // A well-formed but mismatched master key must not split the vault
        // into records encrypted under different keys.
        for record in &doc.key {
            record.open(&key)?;
        }
        let sealed = SealedRecord::seal(&key, account, value)?;
        if let Some(existing) = doc
            .key
            .iter_mut()
            .rev()
            .find(|item| item.account == account)
        {
            *existing = sealed;
        } else {
            doc.key.push(sealed);
        }
        self.write_document(&doc)
    }

    fn remove(&self, account: &str) -> Result<bool, Error> {
        let mut doc = self.read_document()?;
        let before = doc.key.len();
        doc.key.retain(|item| item.account != account);
        if doc.key.len() == before {
            return Ok(false);
        }
        self.write_document(&doc)?;
        Ok(true)
    }
}

impl Vault {
    /// Selects the vault directory. The first write creates it if needed.
    #[must_use]
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn read_document(&self) -> Result<VaultDocument, Error> {
        let Some(raw) = self.read_file(VAULT_FILE_NAME)? else {
            return Ok(VaultDocument::default());
        };
        // TOML diagnostics can quote arbitrary lines from a damaged file.
        toml::from_str(&raw).map_err(|_| {
            damaged("Invalid credentials.vault.toml. Restore the vault from a backup.")
        })
    }

    fn write_document(&self, doc: &VaultDocument) -> Result<(), Error> {
        let body = toml::to_string(doc)
            .map_err(|_| damaged("Could not encode the credentials vault as TOML."))?;
        let contents = format!("{HEADER}\n{body}");
        let tmp = self.write_temporary(VAULT_FILE_NAME, contents.as_bytes())?;
        if let Err(err) = fs::rename(&tmp, self.dir.join(VAULT_FILE_NAME)) {
            remove_staging_file(&tmp);
            return Err(vault_io("replace credentials.vault.toml", err.kind()));
        }
        // The rename has committed the change even if the directory sync fails.
        #[cfg(unix)]
        if let Err(err) = fs::File::open(&self.dir).and_then(|folder| folder.sync_all()) {
            tracing::warn!(kind = %err.kind(), "Could not sync the vault directory");
        }
        Ok(())
    }

    fn read_file(&self, name: &str) -> Result<Option<String>, Error> {
        match fs::read_to_string(self.dir.join(name)) {
            Ok(raw) => Ok(Some(raw)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(vault_io(&format!("read {name}"), err.kind())),
        }
    }

    fn read_key(&self) -> Result<Option<LessSafeKey>, Error> {
        let Some(raw) = self.read_file(KEY_FILE_NAME)? else {
            return Ok(None);
        };
        let hex = raw.trim_matches([' ', '\t', '\r', '\n']);
        if hex.len() != KEY_LEN * 2 || hex.bytes().any(|byte| byte.is_ascii_uppercase()) {
            return Err(invalid_key());
        }
        let bytes = hex_decode(hex).ok_or_else(invalid_key)?;
        aes_key(&bytes).map(Some)
    }

    fn create_key(&self) -> Result<LessSafeKey, Error> {
        let bytes = random_bytes::<KEY_LEN>()?;
        let encoded = format!("{}\n", hex_encode(&bytes));
        let path = self.dir.join(KEY_FILE_NAME);
        let tmp = self.write_temporary(KEY_FILE_NAME, encoded.as_bytes())?;
        // Publish a complete key without replacing a competing writer's key.
        let result = fs::hard_link(&tmp, &path).or_else(|err| {
            if err.kind() == io::ErrorKind::AlreadyExists {
                return Err(err);
            }
            // Filesystems without hard links still need exclusive creation.
            write_new_private_file(&path, encoded.as_bytes())
        });
        remove_staging_file(&tmp);
        match result {
            Ok(()) => aes_key(&bytes),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                self.read_key()?.ok_or_else(missing_key)
            }
            Err(err) => Err(vault_io("create credentials.key", err.kind())),
        }
    }

    fn write_temporary(&self, stem: &str, contents: &[u8]) -> Result<PathBuf, Error> {
        let suffix = hex_encode(&random_bytes::<8>()?);
        let path = self.dir.join(format!("{stem}.{suffix}.rv-tmp"));
        write_new_private_file(&path, contents)
            .map_err(|err| vault_io("write a temporary vault file", err.kind()))?;
        Ok(path)
    }
}

impl SealedRecord {
    fn seal(key: &LessSafeKey, account: &str, value: &[u8]) -> Result<Self, Error> {
        let nonce = random_bytes::<NONCE_LEN>()?;
        let mut sealed = value.to_vec();
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(account.as_bytes()),
            &mut sealed,
        )
        .map_err(|_| Error::setup("vault_encrypt", "Could not encrypt the vault entry."))?;
        Ok(Self {
            account: account.to_owned(),
            version: FORMAT_VERSION,
            nonce: hex_encode(&nonce),
            sealed: hex_encode(&sealed),
        })
    }

    fn open(&self, key: &LessSafeKey) -> Result<Vec<u8>, Error> {
        if self.version != FORMAT_VERSION {
            return Err(damaged(
                "Unsupported vault entry version. Expected version 1.",
            ));
        }
        let nonce: [u8; NONCE_LEN] = hex_decode(&self.nonce)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| damaged("Invalid AES-256-GCM nonce in the credentials vault."))?;
        let mut bytes = hex_decode(&self.sealed)
            .ok_or_else(|| damaged("Invalid ciphertext in the credentials vault."))?;
        let plaintext = key
            .open_in_place(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(self.account.as_bytes()),
                &mut bytes,
            )
            .map_err(|_| {
                damaged("Vault authentication failed. Check the entry and its credentials.key.")
            })?;
        let len = plaintext.len();
        bytes.truncate(len);
        Ok(bytes)
    }
}

fn aes_key(bytes: &[u8]) -> Result<LessSafeKey, Error> {
    UnboundKey::new(&AES_256_GCM, bytes)
        .map(LessSafeKey::new)
        .map_err(|_| invalid_key())
}

fn random_bytes<const N: usize>() -> Result<[u8; N], Error> {
    let mut bytes = [0; N];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| Error::setup("vault_random", "Could not obtain secure vault randomness."))?;
    Ok(bytes)
}

fn damaged(message: &'static str) -> Error {
    Error::setup("vault_damaged", message)
}

fn missing_key() -> Error {
    Error::setup(
        "vault_key_damaged",
        "Missing credentials.key. Restore the original key for this vault.",
    )
}

fn invalid_key() -> Error {
    Error::setup(
        "vault_key_damaged",
        "Expected 64 lowercase hex characters in credentials.key. Restore the original key.",
    )
}

fn vault_io(operation: &str, kind: io::ErrorKind) -> Error {
    with_fact(
        Error::new(
            ErrorCode::Io,
            format!("Could not {operation}: {kind}."),
            format!("Could not {operation}. Check the vault directory and its permissions."),
        ),
        ErrorFact::Reason,
        "vault_io",
    )
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    let (pairs, remainder) = hex.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|&[hi, lo]| Some((nibble(hi)? << 4) | nibble(lo)?))
        .collect()
}

const fn nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn ensure_private_dir(dir: &Path) -> Result<(), Error> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|err| vault_io("create the vault directory", err.kind()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|err| vault_io("restrict vault directory permissions", err.kind()))?;
    }
    Ok(())
}

fn remove_staging_file(path: &Path) {
    if let Err(err) = fs::remove_file(path) {
        tracing::warn!(kind = %err.kind(), "Could not remove a temporary or incomplete vault file");
    }
}

fn write_new_private_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    if let Err(err) = file.write_all(contents).and_then(|()| file.sync_all()) {
        drop(file);
        remove_staging_file(path);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tempfile::TempDir;

    use super::{KEY_FILE_NAME, VAULT_FILE_NAME, Vault};
    use crate::KeyBackend;
    use runvil_types::{Error, ErrorCode, ErrorFact};

    fn temp_dir() -> TempDir {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let test = std::thread::current()
            .name()
            .expect("named test")
            .replace(':', "_");
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("runvil-keys-{test}-{}-{id}", std::process::id());
        tempfile::Builder::new()
            .prefix(&name)
            .rand_bytes(0)
            .tempdir()
            .expect("create isolated vault directory")
    }

    #[test]
    fn round_trip_reopen_update_and_remove_preserve_siblings() -> Result<(), Error> {
        let dir = temp_dir();
        let vault = Vault::new(dir.path().to_owned());
        assert_eq!(vault.get_bytes("GEMINI_API_KEY")?, None);
        assert!(!vault.remove("GEMINI_API_KEY")?);
        assert!(!dir.path().join(KEY_FILE_NAME).exists());

        vault.set_bytes("GEMINI_API_KEY", b"test-gemini")?;
        vault.set_bytes("BRAVE_API_KEY", b"test-brave")?;
        vault.set_bytes("config", b"\x01\x00\xff")?;
        let raw = fs::read_to_string(dir.path().join(VAULT_FILE_NAME)).expect("read vault");
        assert!(!raw.contains("test-gemini"));
        assert!(!raw.contains("test-brave"));
        assert!(raw.contains("[[key]]"));
        assert!(raw.contains("version = 1"));

        let reopened = Vault::new(dir.path().to_owned());
        assert_eq!(
            reopened.get_bytes("GEMINI_API_KEY")?,
            Some(b"test-gemini".to_vec())
        );
        assert_eq!(reopened.get_bytes("config")?, Some(vec![1, 0, 255]));
        reopened.set_bytes("GEMINI_API_KEY", b"changed")?;
        assert_eq!(
            vault.get_bytes("GEMINI_API_KEY")?,
            Some(b"changed".to_vec())
        );
        assert!(reopened.remove("GEMINI_API_KEY")?);
        assert!(!reopened.remove("GEMINI_API_KEY")?);
        assert_eq!(vault.get_bytes("GEMINI_API_KEY")?, None);
        assert_eq!(
            vault.get_bytes("BRAVE_API_KEY")?,
            Some(b"test-brave".to_vec())
        );
        assert!(vault.remove("config")?);
        assert!(vault.remove("BRAVE_API_KEY")?);
        assert_eq!(vault.get_bytes("BRAVE_API_KEY")?, None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn directory_and_replaced_files_are_private() -> Result<(), Error> {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = temp_dir();
        let path = dir.path().join("vault");
        let vault = Vault::new(path.clone());
        vault.set_bytes("config", b"first")?;
        vault.set_bytes("config", b"second")?;
        for file in [path.join(KEY_FILE_NAME), path.join(VAULT_FILE_NAME), path] {
            let mode = fs::metadata(file)
                .expect("read permissions")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }
        Ok(())
    }

    #[test]
    fn account_is_authenticated_and_a_failed_save_preserves_the_vault() -> Result<(), Error> {
        let dir = temp_dir();
        let vault = Vault::new(dir.path().to_owned());
        let path = dir.path().join(VAULT_FILE_NAME);
        vault.set_bytes("GEMINI_API_KEY", b"test-gemini")?;
        let raw = fs::read_to_string(&path).expect("read vault");
        let swapped = raw.replace("GEMINI_API_KEY", "OPENAI_API_KEY");
        fs::write(&path, &swapped).expect("swap account");
        let err = vault
            .get_bytes("OPENAI_API_KEY")
            .expect_err("account mismatch");
        assert_eq!(err.facts[&ErrorFact::Reason], "vault_damaged");
        assert!(vault.set_bytes("config", b"new").is_err());
        assert_eq!(
            fs::read_to_string(path).expect("read unchanged vault"),
            swapped
        );
        Ok(())
    }

    #[test]
    fn damaged_or_missing_key_cannot_replace_existing_credentials() -> Result<(), Error> {
        let dir = temp_dir();
        let vault = Vault::new(dir.path().to_owned());
        let path = dir.path().join(VAULT_FILE_NAME);
        let key = dir.path().join(KEY_FILE_NAME);
        vault.set_bytes("GEMINI_API_KEY", b"test-gemini")?;
        let original = fs::read(&path).expect("read vault");
        fs::remove_file(&key).expect("simulate missing key");
        assert!(vault.get_bytes("GEMINI_API_KEY").is_err());
        assert!(vault.set_bytes("config", b"new").is_err());
        assert!(!key.exists());

        fs::write(&key, "test-invalid-key\n").expect("damage key");
        let err = vault.set_bytes("config", b"new").expect_err("invalid key");
        assert_eq!(err.facts[&ErrorFact::Reason], "vault_key_damaged");
        assert!(!format!("{err:?}").contains("test-invalid-key"));
        assert_eq!(
            fs::read_to_string(key).expect("read key"),
            "test-invalid-key\n"
        );
        assert_eq!(fs::read(path).expect("read unchanged vault"), original);
        Ok(())
    }

    #[test]
    fn malformed_toml_is_neither_disclosed_nor_overwritten() {
        let dir = temp_dir();
        let vault = Vault::new(dir.path().to_owned());
        let path = dir.path().join(VAULT_FILE_NAME);
        let broken = "[[key]]\nsealed = \"synthetic-private-value\n";
        fs::write(&path, broken).expect("write malformed vault");
        let err = vault.get_bytes("config").expect_err("damaged vault");
        assert_eq!(err.facts[&ErrorFact::Reason], "vault_damaged");
        assert!(!format!("{err} {err:?}").contains("synthetic-private-value"));
        assert!(vault.set_bytes("config", b"new").is_err());
        assert!(vault.remove("config").is_err());
        assert_eq!(
            fs::read_to_string(path).expect("read unchanged vault"),
            broken
        );
        assert!(!dir.path().join(KEY_FILE_NAME).exists());
    }

    #[test]
    fn unreadable_vault_is_not_a_missing_entry() {
        let dir = temp_dir();
        let vault = Vault::new(dir.path().to_owned());
        fs::create_dir(dir.path().join(VAULT_FILE_NAME)).expect("block vault file");
        let err = vault.get_bytes("config").expect_err("unreadable vault");
        assert_eq!(err.code, ErrorCode::Io);
    }
}
