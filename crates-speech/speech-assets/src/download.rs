//! Resumable downloads. A partial's URL permits an append; only the pin
//! permits publication. Rehash cache hits instead of trusting timestamps.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use reqwest::{Response, StatusCode, header};
use sha2::{Digest, Sha256};

use crate::cache::{self, digest, file_size, sidecar, write_sidecar};
use crate::pins::Pin;
use crate::{At, Error, Work};

// Includes room for the bundled CUDA libraries. Bound chunked responses too.
const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

impl Work {
    pub(crate) fn model(&self, pin: Pin<'_>) -> Result<PathBuf, Error> {
        let models = cache::directory(&self.root, "models")?;
        let slot = cache::directory(&models, &cache::key(pin.url)[..16])?;
        let path = slot.join(pin.name());
        let _lock = self.lock(&path)?;
        self.blob(pin, &path)?;
        Ok(path)
    }

    // The caller holds the lock through the last use of this file. In
    // particular the archive stays locked until extraction is complete.
    pub(crate) fn blob(&self, pin: Pin<'_>, path: &Path) -> Result<(), Error> {
        self.check()?;
        if let Some(size) = file_size(path)?
            && size <= MAX_BYTES
            && pin.size.is_none_or(|expected| expected == size)
            && digest(self.hash(path, size)?) == pin.sha256
        {
            return metadata(pin, path, size);
        }
        let part = sidecar(path, ".part");
        let source = sidecar(&part, ".source");
        let length = file_size(&part)?.unwrap_or_default();
        let resume = length > 0
            && length <= pin.size.unwrap_or(MAX_BYTES)
            && file_size(&source)? == Some(pin.url.len() as u64)
            && fs::read(&source).at(&source)? == pin.url.as_bytes();

        let mut offset = if resume { length } else { 0 };
        let mut hasher = if resume {
            self.hash(&part, offset)?
        } else {
            Sha256::new()
        };
        // Cancellation may have arrived after the last byte but before publication.
        let mut actual = digest(hasher.clone());
        if offset == 0 || actual != pin.sha256 || pin.size.is_some_and(|size| offset != size) {
            loop {
                let (response, start, total) = self.request(pin, offset)?;
                if start == 0 {
                    hasher = Sha256::new();
                }
                actual = self.transfer(pin, &part, response, start, total, hasher)?;
                if actual == pin.sha256 {
                    break;
                }
                // A corrupted prefix can poison a valid suffix. Retry exactly
                // once from zero, and never resume a complete bad response.
                fs::remove_file(&source).at(&source)?;
                if start == 0 {
                    return Err(Error::Invalid(format!(
                        "{} SHA-256 mismatch: expected {}, got {actual}",
                        pin.name(),
                        pin.sha256
                    )));
                }
                offset = 0;
                hasher = Sha256::new();
            }
        }
        self.check()?;
        let size = fs::metadata(&part).at(&part)?.len();
        metadata(pin, path, size)?;
        self.check()?;
        fs::rename(&part, path).at(path)?;
        fs::remove_file(&source).at(&source)?;
        Ok(())
    }

    pub(crate) fn hash(&self, path: &Path, size: u64) -> Result<Sha256, Error> {
        let label = format!(
            "Verifying {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        );
        self.report(&label, 0, Some(size))?;
        let mut file = File::open(path).at(path)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0; 128 * 1024];
        let mut done = 0;
        loop {
            let count = file.read(&mut buffer).at(path)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
            done += count as u64;
            self.report(&label, done, Some(size))?;
        }
        if done != size {
            return Err(Error::Invalid(format!(
                "{} changed during verification",
                path.display()
            )));
        }
        Ok(hasher)
    }

    fn request(
        &self,
        pin: Pin<'_>,
        mut offset: u64,
    ) -> Result<(Response, u64, Option<u64>), Error> {
        let error =
            |source: reqwest::Error| Error::Download(pin.name().to_owned(), source.without_url());
        loop {
            self.check()?;
            let mut request = self
                .client
                .get(pin.url)
                .header(header::ACCEPT_ENCODING, "identity");
            if offset > 0 {
                request = request.header(header::RANGE, format!("bytes={offset}-"));
            }
            let response = self.wait(request.send())?.map_err(error)?;
            match response.status() {
                StatusCode::OK => {
                    // A server may ignore Range and return the complete blob.
                    let size = response.content_length();
                    return Ok((response, 0, size));
                }
                StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE if offset > 0 => {
                    if response.status() == StatusCode::PARTIAL_CONTENT
                        && let Some(total) = range_total(&response, offset)
                    {
                        return Ok((response, offset, Some(total)));
                    }
                    offset = 0;
                }
                status => {
                    response.error_for_status().map_err(error)?;
                    return Err(Error::Invalid(format!(
                        "{}: unexpected HTTP status {status}",
                        pin.name()
                    )));
                }
            }
        }
    }

    fn transfer(
        &self,
        pin: Pin<'_>,
        part: &Path,
        mut response: Response,
        mut downloaded: u64,
        total: Option<u64>,
        mut hasher: Sha256,
    ) -> Result<String, Error> {
        let limit = pin.size.unwrap_or(MAX_BYTES);
        if let Some(size) = total
            && (size > limit || pin.size.is_some_and(|expected| size != expected))
        {
            return Err(Error::Invalid(format!(
                "{}: unexpected length {size}, limit {limit}",
                pin.name()
            )));
        }
        let total = total.or(pin.size);
        let label = format!("Downloading {}", pin.name());
        self.report(&label, downloaded, total)?;
        let file = if downloaded == 0 {
            // Replace the old inode before recording new provenance. A crash
            // cannot label an unrelated partial as belonging to this URL.
            let parent = part
                .parent()
                .ok_or_else(|| Error::UnsafePath(part.to_owned()))?;
            let fresh = tempfile::NamedTempFile::new_in(parent).at(part)?;
            let file = fresh
                .persist(part)
                .map_err(|error| Error::Io(part.to_owned(), error.error))?;
            write_sidecar(&sidecar(part, ".source"), pin.url.as_bytes())?;
            file
        } else {
            OpenOptions::new().append(true).open(part).at(part)?
        };
        let mut output = BufWriter::new(file);
        while let Some(chunk) = self
            .wait(response.chunk())?
            .map_err(|source| Error::Download(pin.name().to_owned(), source.without_url()))?
        {
            downloaded += chunk.len() as u64;
            if downloaded > total.unwrap_or(limit) {
                return Err(Error::Invalid(format!(
                    "{} exceeds its byte limit",
                    pin.name()
                )));
            }
            output.write_all(&chunk).at(part)?;
            hasher.update(&chunk);
            self.report(&label, downloaded, total)?;
        }
        output.flush().at(part)?;
        output.get_ref().sync_all().at(part)?;
        if let Some(expected) = total
            && downloaded != expected
        {
            return Err(Error::Invalid(format!(
                "{} ended at {downloaded} of {expected} bytes",
                pin.name()
            )));
        }
        Ok(digest(hasher))
    }
}

fn range_total(response: &Response, offset: u64) -> Option<u64> {
    let value = response
        .headers()
        .get(header::CONTENT_RANGE)?
        .to_str()
        .ok()?;
    let (span, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = span.split_once('-')?;
    let total = total.parse::<u64>().ok()?;
    let end = end.parse::<u64>().ok()?;
    (start.parse::<u64>().ok()? == offset
        && end >= offset
        && end.checked_add(1)? == total
        && response
            .content_length()
            .is_none_or(|size| size == total - offset))
    .then_some(total)
}

fn metadata(pin: Pin<'_>, path: &Path, size: u64) -> Result<(), Error> {
    // Other cache consumers inventory the sidecars without reading model bytes.
    let record = serde_json::json!({"source": pin.url, "sha256": pin.sha256, "size_bytes": size});
    write_sidecar(&sidecar(path, ".meta.json"), record.to_string().as_bytes())
}
