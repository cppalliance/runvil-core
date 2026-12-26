//! Stage a complete library tree and its integrity marker before publication.

use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::cache::{self, digest};
use crate::pins::Runtime;
use crate::{At, Error, Work};

const MARKER: &str = ".runvil-install";
const RECORD_BYTES: u64 = 2 * (64 + 1); // Two hex SHA-256 values with newlines.
const MAX_ENTRIES: usize = 1024;
const MAX_EXPANDED: u64 = 4 * 1024 * 1024 * 1024;

impl Work {
    pub(crate) fn library(&self, runtime: Runtime<'_>) -> Result<PathBuf, Error> {
        let archive = cache::directory(&self.root, "downloads")?.join(runtime.archive.name());
        let _archive_lock = self.lock(&archive)?;
        self.blob(runtime.archive, &archive)?;

        let family = cache::directory(&self.root, "whisper.cpp")?;
        let install = family.join(format!("b4938-{}", runtime.platform));
        let _install_lock = self.lock(&install)?;
        let present = cache::inspect(&install)?;
        if present.as_ref().is_some_and(fs::Metadata::is_dir) {
            let marker = install.join(MARKER);
            if cache::file_size(&marker)? == Some(RECORD_BYTES) {
                let record = fs::read(&marker).at(&marker)?;
                let (expected, library) = self.tree(&install, runtime)?;
                if record == expected.as_bytes()
                    && let Some(relative) = library
                {
                    return Ok(install.join(relative));
                }
            }
        }

        let stage = tempfile::Builder::new()
            .prefix("install-")
            .tempdir_in(&family)
            .at(&family)?;
        let next = cache::directory(stage.path(), "next")?;
        self.extract(&archive, &next)?;
        let (record, library) = self.tree(&next, runtime)?;
        let relative = library.ok_or_else(|| {
            Error::Invalid(format!(
                "{} must contain exactly one {}",
                runtime.archive.name(),
                runtime.library
            ))
        })?;
        cache::write_sidecar(&next.join(MARKER), record.as_bytes())?;
        self.check()?;
        // A nonempty directory cannot be replaced in one rename. Keep the
        // previous tree until the new one is complete and restore it on error.
        let previous = stage.path().join("previous");
        if present.is_some() {
            fs::rename(&install, &previous).at(&install)?;
        }
        if let Err(error) = fs::rename(&next, &install) {
            if present.is_some() {
                fs::rename(&previous, &install).at(&install)?;
            }
            return Err(Error::Io(install, error));
        }
        Ok(install.join(relative))
    }

    fn extract(&self, archive: &Path, stage: &Path) -> Result<(), Error> {
        let file = File::open(archive).at(archive)?;
        let mut zip = ZipArchive::new(BufReader::new(file))?;
        if zip.len() > MAX_ENTRIES {
            return Err(Error::Invalid(format!("ZIP exceeds {MAX_ENTRIES} members")));
        }
        let mut total = 0_u64;
        for index in 0..zip.len() {
            total = total.saturating_add(zip.by_index_raw(index)?.size());
            if total > MAX_EXPANDED {
                return Err(Error::Invalid(format!(
                    "ZIP expands past {MAX_EXPANDED} bytes"
                )));
            }
        }
        let label = format!(
            "Extracting {}",
            archive.file_name().unwrap_or_default().to_string_lossy()
        );
        let mut done = 0;
        self.report(&label, done, Some(total))?;
        let mut buffer = vec![0; 128 * 1024];
        for index in 0..zip.len() {
            self.check()?;
            let mut entry = zip.by_index(index)?;
            let name = entry.name()?.into_owned();
            let mode = entry.unix_mode();
            let kind = mode.unwrap_or_default() & 0o170_000;
            let expected = if entry.is_dir() { 0o040_000 } else { 0o100_000 };
            if entry.enclosed_name().is_none()
                || !safe_name(&name)
                || (kind != 0 && kind != expected)
            {
                return Err(Error::Invalid(format!("unsafe ZIP member {name:?}")));
            }
            let mut parent = stage.to_owned();
            let mut components = name.trim_end_matches('/').split('/').peekable();
            while let Some(component) = components.next() {
                if components.peek().is_some() || entry.is_dir() {
                    parent = cache::directory(&parent, component)?;
                    continue;
                }
                let target = parent.join(component);
                let mut out = File::create_new(&target).at(&target)?;
                let mut remaining = entry.size();
                loop {
                    let count = entry.read(&mut buffer).at(archive)?;
                    if count == 0 {
                        break;
                    }
                    remaining = remaining
                        .checked_sub(count as u64)
                        .ok_or_else(|| Error::Invalid(format!("oversized ZIP member {name:?}")))?;
                    out.write_all(&buffer[..count]).at(&target)?;
                    done += count as u64;
                    self.report(&label, done, Some(total))?;
                }
                if remaining != 0 {
                    return Err(Error::Invalid(format!("incomplete ZIP member {name:?}")));
                }
                #[cfg(unix)]
                if let Some(mode) = mode {
                    use std::os::unix::fs::PermissionsExt as _;
                    out.set_permissions(fs::Permissions::from_mode(mode & 0o777))
                        .at(&target)?;
                }
                out.sync_all().at(&target)?;
            }
        }
        Ok(())
    }

    // Match the shared cache's record: archive pin, then a digest of sorted
    // relative paths, permission bits and content hashes. Include every
    // sibling the native loader could resolve, not just libwhisper.
    fn tree(&self, root: &Path, runtime: Runtime<'_>) -> Result<(String, Option<PathBuf>), Error> {
        let mut directories = vec![PathBuf::new()];
        let mut files = Vec::new();
        let mut libraries = Vec::new();
        let mut count = 0;
        let mut bytes = 0_u64;
        while let Some(directory) = directories.pop() {
            let path = root.join(&directory);
            for entry in fs::read_dir(&path).at(&path)? {
                self.check()?;
                let entry = entry.at(&path)?;
                let relative = directory.join(entry.file_name());
                if relative == Path::new(MARKER) {
                    continue;
                }
                count += 1;
                if count > MAX_ENTRIES {
                    return Err(Error::Invalid(format!(
                        "runtime exceeds {MAX_ENTRIES} entries"
                    )));
                }
                let path = entry.path();
                let meta = cache::inspect(&path)?.ok_or_else(|| Error::UnsafePath(path.clone()))?;
                if meta.is_dir() {
                    directories.push(relative);
                } else {
                    bytes = bytes.saturating_add(meta.len());
                    if bytes > MAX_EXPANDED {
                        return Err(Error::Invalid(format!(
                            "runtime exceeds {MAX_EXPANDED} bytes"
                        )));
                    }
                    if entry.file_name() == runtime.library {
                        libraries.push(relative.clone());
                    }
                    let key = relative
                        .to_str()
                        .ok_or_else(|| Error::UnsafePath(path.clone()))?
                        .replace('\\', "/");
                    files.push((key, path, meta));
                }
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let mut tree = Sha256::new();
        for (name, path, meta) in files {
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt as _;
                meta.permissions().mode() & 0o7777
            };
            #[cfg(not(unix))]
            let mode = 0_u32;
            tree.update((name.len() as u64).to_le_bytes());
            tree.update(name.as_bytes());
            tree.update(mode.to_le_bytes());
            tree.update(digest(self.hash(&path, meta.len())?).as_bytes());
        }
        let record = format!("{}\n{}\n", runtime.archive.sha256, digest(tree));
        Ok((
            record,
            if libraries.len() == 1 {
                libraries.pop()
            } else {
                None
            },
        ))
    }
}

// Use the portable subset the runtime bundles need. Check both platforms'
// separators, device aliases, stream names and normalization on every OS.
fn safe_name(name: &str) -> bool {
    let path = name.strip_suffix('/').unwrap_or(name);
    path.split('/').all(|component| {
        if component.is_empty()
            || component.ends_with('.')
            || component.eq_ignore_ascii_case(MARKER)
            || !component
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
        {
            return false;
        }
        let stem = component
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            && !matches!(
                stem.as_bytes(),
                [b'C', b'O', b'M', b'0'..=b'9'] | [b'L', b'P', b'T', b'0'..=b'9']
            )
    })
}
