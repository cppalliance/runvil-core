use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::{AssetError, Progress, Runtime};

pub(super) struct Pin<'a> {
    pub(super) url: String,
    pub(super) digest: &'a str,
    pub(super) filename: String,
    /// Runtime archives must always verify the extracted dependencies too.
    pub(super) runtime: Option<Runtime>,
}

/// Builds an immutable installation beside its final name, then publishes
/// the complete directory in one rename. Concurrent installers can verify
/// and reuse the winner because only a complete installation has that name.
pub(super) fn acquire(
    parent: &Path,
    version: &str,
    pin: &Pin<'_>,
    seed: Option<&Path>,
    progress: Option<&dyn Progress>,
    cancel: &CancellationToken,
) -> Result<PathBuf, AssetError> {
    check_cancel(cancel)?;
    let destination = parent.join(version);
    if let Some(path) = cached(&destination, pin, cancel)? {
        return Ok(path);
    }

    let previous =
        (seed.is_none() && pin.runtime.is_some() && version != pin.digest).then_some(parent);
    StagedInstall::new(parent)?
        .verify(pin, seed, previous, progress, cancel)?
        .publish(&destination, pin, cancel)
}

struct StagedInstall(tempfile::TempDir);
struct VerifiedInstall(tempfile::TempDir);

impl StagedInstall {
    fn new(parent: &Path) -> Result<Self, AssetError> {
        tempfile::Builder::new()
            .prefix(".install-")
            .tempdir_in(parent)
            .map(Self)
            .map_err(|source| AssetError::io(parent, source))
    }

    fn verify(
        self,
        pin: &Pin<'_>,
        seed: Option<&Path>,
        previous: Option<&Path>,
        progress: Option<&dyn Progress>,
        cancel: &CancellationToken,
    ) -> Result<VerifiedInstall, AssetError> {
        let downloaded = self.0.path().join(&pin.filename);
        let copied = match (seed, previous) {
            (Some(path), _) => copy_seed(path, &downloaded, pin.digest, cancel)?,
            (_, Some(parent)) => copy_previous_archive(parent, pin, &downloaded, cancel)?,
            _ => false,
        };
        if !copied {
            download(&downloaded, pin, progress, cancel, Duration::from_secs(60))?;
        }
        if let Some(runtime) = pin.runtime {
            let files = self.0.path().join("lib");
            fs::create_dir(&files).map_err(|source| AssetError::io(&files, source))?;
            archive(&downloaded, &files, runtime, ArchiveAction::Extract, cancel)?;
        }
        Ok(VerifiedInstall(self.0))
    }
}

impl VerifiedInstall {
    fn publish(
        self,
        destination: &Path,
        pin: &Pin<'_>,
        cancel: &CancellationToken,
    ) -> Result<PathBuf, AssetError> {
        check_cancel(cancel)?;
        match fs::rename(self.0.path(), destination) {
            Ok(()) => Ok(asset_path(destination, pin)),
            Err(_) if destination.exists() => verify(destination, pin, cancel),
            Err(source) => Err(AssetError::io(destination, source)),
        }
    }
}

fn asset_path(directory: &Path, pin: &Pin<'_>) -> PathBuf {
    pin.runtime.map_or_else(
        || directory.join(&pin.filename),
        |runtime| directory.join("lib").join(runtime.library_name()),
    )
}

// Only a missing release is a cache miss. A missing file *inside* an
// existing release indicates an incomplete or damaged installation.
pub(super) fn cached(
    directory: &Path,
    pin: &Pin<'_>,
    cancel: &CancellationToken,
) -> Result<Option<PathBuf>, AssetError> {
    match fs::symlink_metadata(directory) {
        Ok(_) => verify(directory, pin, cancel).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(AssetError::io(directory, source)),
    }
}

fn verify(
    directory: &Path,
    pin: &Pin<'_>,
    cancel: &CancellationToken,
) -> Result<PathBuf, AssetError> {
    require_directory(directory)?;
    let blob = directory.join(&pin.filename);
    verify_digest(&blob, pin.digest, cancel)?;
    if let Some(runtime) = pin.runtime {
        archive(
            &blob,
            &directory.join("lib"),
            runtime,
            ArchiveAction::Verify,
            cancel,
        )?;
    }
    Ok(asset_path(directory, pin))
}

// A CPU library update changes the installation key but leaves the release
// ZIP unchanged. Reuse only verified archive bytes, never extracted files.
fn copy_previous_archive(
    parent: &Path,
    pin: &Pin<'_>,
    destination: &Path,
    cancel: &CancellationToken,
) -> Result<bool, AssetError> {
    let Ok(entries) = fs::read_dir(parent) else {
        return Ok(false);
    };
    for entry in entries.flatten() {
        check_cancel(cancel)?;
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|name| name.strip_prefix(pin.digest)) else {
            continue;
        };
        // Legacy keys contain just the archive digest. Newer ones append
        // the CPU digest, separated by a hyphen.
        if !suffix.is_empty()
            && !suffix.strip_prefix('-').is_some_and(|hash| {
                hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        {
            continue;
        }
        let directory = entry.path();
        if require_directory(&directory).is_ok()
            && copy_seed(
                &directory.join(&pin.filename),
                destination,
                pin.digest,
                cancel,
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn copy_seed(
    seed: &Path,
    destination: &Path,
    expected: &str,
    cancel: &CancellationToken,
) -> Result<bool, AssetError> {
    let Ok(input) = open_regular(seed) else {
        return Ok(false);
    };
    let mut output =
        File::create(destination).map_err(|source| AssetError::io(destination, source))?;
    let digest = copy_digest(input, &mut output, destination, cancel)?;
    if digest == expected {
        output
            .sync_all()
            .map_err(|source| AssetError::io(destination, source))?;
        return Ok(true);
    }
    Ok(false)
}

fn download(
    destination: &Path,
    pin: &Pin<'_>,
    progress: Option<&dyn Progress>,
    cancel: &CancellationToken,
    read_timeout: Duration,
) -> Result<(), AssetError> {
    check_cancel(cancel)?;
    if let Some(progress) = progress {
        progress.set_text(&format!("Downloading {}", pin.filename));
    }
    // This API runs on a blocking thread. Drive HTTP here so cancellation
    // can interrupt a stalled handshake or body read as well as file copies.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| AssetError::io(destination, source))?;
    let mut file =
        File::create(destination).map_err(|source| AssetError::io(destination, source))?;
    let transfer = async {
        let client = reqwest::Client::builder()
            .user_agent(concat!("runvil-speech-assets/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            // reqwest starts this timer while awaiting response headers,
            // then resets it for each body read. Large models can take minutes.
            .read_timeout(read_timeout)
            .build()?;
        let mut body = client.get(&pin.url).send().await?.error_for_status()?;
        let mut hasher = Sha256::new();
        while let Some(chunk) = body.chunk().await? {
            check_cancel(cancel)?;
            file.write_all(&chunk)
                .map_err(|source| AssetError::io(destination, source))?;
            hasher.update(&chunk);
        }
        check_digest(destination, pin.digest, hex_digest(&hasher.finalize()))
    };
    runtime
        .block_on(cancel.run_until_cancelled(transfer))
        .ok_or(AssetError::Cancelled)??;
    file.sync_all()
        .map_err(|source| AssetError::io(destination, source))
}

fn verify_digest(
    path: &Path,
    expected: &str,
    cancel: &CancellationToken,
) -> Result<(), AssetError> {
    let mut file = open_regular(path)?;
    let digest = copy_digest(&mut file, &mut io::sink(), path, cancel)?;
    check_digest(path, expected, digest)
}

fn check_digest(path: &Path, expected: &str, actual: String) -> Result<(), AssetError> {
    if expected == actual {
        return Ok(());
    }
    Err(AssetError::Digest {
        path: path.to_owned(),
        expected: expected.to_owned(),
        actual,
    })
}

fn copy_digest(
    mut reader: impl Read,
    mut writer: impl Write,
    path: &Path,
    cancel: &CancellationToken,
) -> Result<String, AssetError> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        check_cancel(cancel)?;
        let size = reader
            .read(&mut buffer)
            .map_err(|source| AssetError::io(path, source))?;
        if size == 0 {
            return Ok(hex_digest(&hasher.finalize()));
        }
        let chunk = &buffer[..size];
        writer
            .write_all(chunk)
            .map_err(|source| AssetError::io(path, source))?;
        hasher.update(chunk);
    }
}

fn hex_digest(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    digest
        .iter()
        .flat_map(|&byte| {
            [
                char::from(HEX[usize::from(byte >> 4)]),
                char::from(HEX[usize::from(byte & 15)]),
            ]
        })
        .collect()
}

#[derive(Clone, Copy)]
enum ArchiveAction {
    Extract,
    Verify,
}

/// The pinned release archives consist entirely of regular sibling files.
/// Compare every file with the verified zip on a cache hit, since the loader
/// also opens the libraries imported by the main library.
fn archive(
    zip_path: &Path,
    directory: &Path,
    runtime: Runtime,
    action: ArchiveAction,
    cancel: &CancellationToken,
) -> Result<(), AssetError> {
    require_directory(directory)?;
    let mut zip = zip::ZipArchive::new(BufReader::new(open_regular(zip_path)?))?;
    let mut names = HashSet::new();
    let cpu = runtime.cpu_library();
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        let name = entry.name()?.into_owned();
        let path = directory.join(&name);
        // Replace only the exact CPU filenames pinned for this archive.
        let replacement = cpu
            .as_ref()
            .filter(|cpu| cpu.names.contains(&name.as_str()));
        if !valid_filename(&name)
            || !entry.is_file()
            || entry
                .unix_mode()
                .is_some_and(|mode| !matches!(mode & 0o170_000, 0 | 0o100_000))
            || !names.insert(name)
        {
            return Err(AssetError::InvalidEntry(path));
        }
        if matches!(action, ArchiveAction::Extract) {
            let mut file =
                File::create_new(&path).map_err(|source| AssetError::io(&path, source))?;
            if let Some(cpu) = replacement {
                let digest = copy_digest(cpu.bytes, &mut file, &path, cancel)?;
                check_digest(&path, cpu.digest, digest)?;
            } else {
                copy_digest(&mut entry, &mut file, &path, cancel)?;
            }
            file.sync_all()
                .map_err(|source| AssetError::io(&path, source))?;
        } else if let Some(cpu) = replacement {
            verify_digest(&path, cpu.digest, cancel)?;
        } else {
            let digest = copy_digest(&mut entry, io::sink(), &path, cancel)?;
            verify_digest(&path, &digest, cancel)?;
        }
    }

    if let Some(cpu) = cpu {
        for &name in cpu.names {
            if !names.contains(name) {
                return Err(AssetError::InvalidEntry(directory.join(name)));
            }
        }
    }
    let library = runtime.library_name();
    if !names.contains(library) {
        return Err(AssetError::InvalidEntry(directory.join(library)));
    }
    for entry in fs::read_dir(directory).map_err(|source| AssetError::io(directory, source))? {
        let entry = entry.map_err(|source| AssetError::io(directory, source))?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| names.contains(name))
        {
            return Err(AssetError::InvalidEntry(entry.path()));
        }
    }
    Ok(())
}

fn valid_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn open_regular(path: &Path) -> Result<File, AssetError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| AssetError::io(path, source))?;
    if !metadata.is_file() {
        return Err(AssetError::InvalidEntry(path.to_owned()));
    }
    File::open(path).map_err(|source| AssetError::io(path, source))
}

pub(super) fn require_directory(path: &Path) -> Result<(), AssetError> {
    let metadata = fs::symlink_metadata(path).map_err(|source| AssetError::io(path, source))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(AssetError::InvalidEntry(path.to_owned()));
        }
    }
    if !metadata.is_dir() {
        return Err(AssetError::InvalidEntry(path.to_owned()));
    }
    Ok(())
}

pub(super) fn check_cancel(cancel: &CancellationToken) -> Result<(), AssetError> {
    if cancel.is_cancelled() {
        return Err(AssetError::Cancelled);
    }
    Ok(())
}

#[cfg(all(test, not(miri)))]
mod tests;
