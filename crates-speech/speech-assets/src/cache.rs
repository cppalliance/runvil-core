//! Cache names and locks shared with other publishers of the pinned files.

use std::fs::{self, File, Metadata, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::{At, Error, Work};

pub(crate) fn open(root: &Path) -> Result<(), Error> {
    if root.as_os_str().is_empty() {
        return Err(Error::UnsafePath(root.to_owned()));
    }
    #[cfg(windows)]
    let new_root = inspect(root)?.is_none();
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.recursive(true).create(root).at(root)?;
    require_directory(root)?;
    // The caller owns existing directories. Reject a shared writable root
    // instead of changing permissions on a directory the caller supplied.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if fs::metadata(root).at(root)?.permissions().mode() & 0o022 != 0 {
            return Err(Error::UnsafePath(root.to_owned()));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        if new_root {
            restrict_new_root(root)?;
        }
        let output = std::process::Command::new("icacls")
            .arg(std::path::absolute(root).at(root)?)
            .creation_flags(0x0800_0000)
            .output()
            .at(root)?;
        let listing = String::from_utf8_lossy(&output.stdout);
        if !output.status.success()
            || listing.lines().any(|line| {
                [
                    "Everyone:",
                    "Authenticated Users:",
                    "\\Users:",
                    "Todos:",
                    "Jeder:",
                ]
                .iter()
                .any(|principal| line.contains(principal))
                    && ["(F)", "(M)", "(W)", "(WD)", "(AD)"]
                        .iter()
                        .any(|grant| line.contains(grant))
            })
        {
            return Err(Error::UnsafePath(root.to_owned()));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn restrict_new_root(root: &Path) -> Result<(), Error> {
    use std::os::windows::process::CommandExt as _;
    use std::process::Command;

    let identity = Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .creation_flags(0x0800_0000)
        .output()
        .at(root)?;
    let row = String::from_utf8_lossy(&identity.stdout);
    let sid = row
        .trim_end()
        .rsplit_once("\",\"")
        .and_then(|(_, sid)| sid.strip_suffix('"'))
        .filter(|sid| {
            identity.status.success()
                && sid.starts_with("S-1-")
                && sid[4..].split('-').all(|part| part.parse::<u64>().is_ok())
        })
        .ok_or_else(|| Error::UnsafePath(root.to_owned()))?;
    let acl = Command::new("icacls")
        .arg(std::path::absolute(root).at(root)?)
        .args(["/inheritance:r", "/grant:r", &format!("*{sid}:(OI)(CI)F")])
        .creation_flags(0x0800_0000)
        .output()
        .at(root)?;
    if !acl.status.success() {
        return Err(Error::Io(
            root.to_owned(),
            io::Error::other(String::from_utf8_lossy(&acl.stderr).into_owned()),
        ));
    }
    Ok(())
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        metadata.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    {
        metadata.is_symlink()
    }
}

pub(crate) fn inspect(path: &Path) -> Result<Option<Metadata>, Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !is_link(&meta) && (meta.is_file() || meta.is_dir()) => Ok(Some(meta)),
        Ok(_) => Err(Error::UnsafePath(path.to_owned())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::Io(path.to_owned(), error)),
    }
}

fn require_directory(path: &Path) -> Result<(), Error> {
    if inspect(path)?.is_some_and(|meta| meta.is_dir()) {
        Ok(())
    } else {
        Err(Error::UnsafePath(path.to_owned()))
    }
}

pub(crate) fn file_size(path: &Path) -> Result<Option<u64>, Error> {
    match inspect(path)? {
        Some(meta) if meta.is_file() => Ok(Some(meta.len())),
        Some(_) => Err(Error::UnsafePath(path.to_owned())),
        None => Ok(None),
    }
}

// Every parent is checked before descending into the next component.
pub(crate) fn directory(parent: &Path, name: &str) -> Result<PathBuf, Error> {
    let path = parent.join(name);
    if Path::new(name).file_name() != Some(name.as_ref()) {
        return Err(Error::UnsafePath(path));
    }
    if let Err(error) = fs::create_dir(&path)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(Error::Io(path, error));
    }
    require_directory(&path)?;
    Ok(path)
}

pub(crate) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

pub(crate) fn write_sidecar(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::UnsafePath(path.to_owned()))?;
    if file_size(path)? == Some(bytes.len() as u64) && fs::read(path).at(path)? == bytes {
        return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new_in(parent).at(path)?;
    file.write_all(bytes).at(path)?;
    file.as_file().sync_all().at(path)?;
    file.persist(path)
        .map_err(|error| Error::Io(path.to_owned(), error.error))?;
    Ok(())
}

pub(crate) fn digest(hasher: Sha256) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut text = String::with_capacity(64);
    for byte in hasher.finalize() {
        text.push(char::from(HEX[usize::from(byte >> 4)]));
        text.push(char::from(HEX[usize::from(byte & 15)]));
    }
    text
}

pub(crate) fn key(text: &str) -> String {
    digest(Sha256::new().chain_update(text.as_bytes()))
}

impl Work {
    pub(crate) fn lock(&self, path: &Path) -> Result<File, Error> {
        self.check()?;
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| Error::UnsafePath(path.to_owned()))?;
        let key = key(&relative.to_string_lossy().replace('\\', "/"));
        let lock_path = directory(&self.root, ".locks")?.join(format!("{key}.lock"));
        file_size(&lock_path)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .at(&lock_path)?;
        let mut waiting = false;
        loop {
            self.check()?;
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(TryLockError::Error(error)) => return Err(Error::Io(lock_path, error)),
                Err(TryLockError::WouldBlock) => {
                    if !waiting {
                        self.report(&format!("Waiting for {}", relative.display()), 0, None)?;
                        waiting = true;
                    }
                    self.wait(tokio::time::sleep(Duration::from_millis(50)))?;
                }
            }
        }
    }
}
