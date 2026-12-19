//! Finding a Gateway on this machine through the `gateway.json` it writes.
//!
//! The Gateway writes `gateway.json` into `<home>/.runvil/run` after it binds.
//! The file holds the loopback port, the bearer key, the process id, the boot
//! epoch, the version, and the start time. This module only reads it. It
//! trusts the file after one proof: the process is alive, it runs the Gateway
//! program, and its health endpoint and a key-gated route answer on one
//! socket. Writing the file, launching a Gateway, and stopping one belong to
//! the Gateway and to the programs that launch it.
//!
//! The file is the contract between a Gateway and the readers of it. The
//! Gateway repository holds the fixture that fixes its fields, and this crate
//! keeps a copy of that fixture to read in its tests.

use std::env;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use runvil_types::{Error, ErrorCode};
use serde::Deserialize;

mod liveness;
mod sys;

/// The gateway discovery file's name inside the run directory.
const GATEWAY_DISCOVERY_FILE_NAME: &str = "gateway.json";

/// The oldest Gateway this client works with, as (major, minor, patch). It is
/// the first Gateway release, 0.3.0, whose `gateway.json` already has all six
/// fields.
const MIN_GATEWAY_VERSION: (u64, u64, u64) = (0, 3, 0);

/// The on-disk gateway discovery file naming a running Gateway's loopback
/// port and bearer key.
///
/// Readers must tolerate unknown fields: a newer Gateway may write fields
/// an older reader does not know, and serde ignores them. The type only
/// deserializes, because this client never writes the file.
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct DiscoveryFile {
    /// The Gateway's bound port; readers connect to `127.0.0.1:{port}`.
    pub(crate) port: u16,
    /// The bearer key the Gateway expects.
    pub(crate) api_key: String,
    /// The Gateway process id.
    pub(crate) pid: u32,
    /// The Gateway's boot instant in unix seconds.
    pub(crate) epoch: u64,
    /// The Gateway crate version.
    pub(crate) version: String,
    /// RFC 3339 rendering of the boot instant.
    pub(crate) started_at: String,
}

impl fmt::Debug for DiscoveryFile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DiscoveryFile")
            .field("port", &self.port)
            .field("api_key", &"[REDACTED]")
            .field("pid", &self.pid)
            .field("epoch", &self.epoch)
            .field("version", &"[REDACTED]")
            .field("started_at", &"[REDACTED]")
            .finish()
    }
}

impl DiscoveryFile {
    /// Whether the file names one particular Gateway boot.
    pub(crate) fn has_boot_identity(&self) -> bool {
        self.epoch != 0 && !self.started_at.trim().is_empty()
    }

    /// The reason the file fails validation, or `None` when it is valid.
    ///
    /// Validation covers the fields that attaching depends on: a real port, a
    /// real key, a real pid. The remaining fields are informational.
    #[must_use]
    pub(crate) fn validation_error(&self) -> Option<&'static str> {
        if self.port == 0 {
            return Some("port must not be 0");
        }
        if self.api_key.is_empty() {
            return Some("api_key must not be empty");
        }
        if self.api_key.contains(['\r', '\n']) {
            return Some("api_key must not contain line breaks");
        }
        if self.pid == 0 {
            return Some("pid must not be 0");
        }
        None
    }

    /// Reads and validates the gateway discovery file in `run_dir`,
    /// returning `None` when no file exists.
    ///
    /// # Errors
    /// Returns an [`ErrorCode::Unavailable`] error when the file exists but
    /// cannot be read, is not valid JSON, or fails validation.
    fn read(run_dir: &Path) -> Result<Option<DiscoveryFile>, Error> {
        let path = gateway_discovery_file_path(run_dir);
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(Error::specific(
                    ErrorCode::Unavailable,
                    format!("read {}", path.display()),
                )
                .with_cause(&error));
            }
        };
        let file: DiscoveryFile = serde_json::from_str(&raw).map_err(|source| {
            Error::specific(ErrorCode::Unavailable, format!("parse {}", path.display()))
                .with_cause(&source)
        })?;
        if let Some(reason) = file.validation_error() {
            return Err(Error::specific(
                ErrorCode::Unavailable,
                format!(
                    "invalid gateway discovery file {}: {reason}",
                    path.display()
                ),
            ));
        }
        Ok(Some(file))
    }

    /// Builds a string containing the local address the Gateway is running on,
    /// for example if the Gateway is running on port `12345` this would
    /// give `http://127.0.0.1:12345`
    #[must_use]
    pub(crate) fn local_addr(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

/// The run directory under the state dir: `<home>/.runvil/run`.
#[must_use]
fn run_dir(home: &Path) -> PathBuf {
    home.join(".runvil").join("run")
}

/// This process's default run directory: the user profile's `.runvil/run`.
///
/// Returns `None` when the user profile directory cannot be located.
#[must_use]
pub(crate) fn default_run_dir() -> Option<PathBuf> {
    env::home_dir().map(|home| run_dir(&home))
}

/// The gateway discovery file inside `run_dir`.
#[must_use]
fn gateway_discovery_file_path(run_dir: &Path) -> PathBuf {
    run_dir.join(GATEWAY_DISCOVERY_FILE_NAME)
}

/// Reads `gateway.json` in `run_dir` and proves it names a live Gateway.
///
/// `Ok(None)` means there is no file. A file that fails validation, or that
/// names a Gateway that is not live, is an error that says why. The file is
/// never deleted: only the process that launches a Gateway may remove it, and
/// this reader may be racing the Gateway's own write.
pub(crate) fn read_live(run_dir: &Path) -> Result<Option<DiscoveryFile>, Error> {
    let Some(file) = DiscoveryFile::read(run_dir)? else {
        return Ok(None);
    };
    match liveness::prove_live(file) {
        Ok(file) => Ok(Some(file)),
        Err(reason) => Err(Error::specific(
            ErrorCode::Unavailable,
            format!("the gateway discovery file is stale: {reason}"),
        )),
    }
}

/// Refuses a Gateway older than [`MIN_GATEWAY_VERSION`], and a version that is
/// not `major.minor.patch`.
pub(crate) fn check_version(version: &str) -> Result<(), Error> {
    let Some(found) = parse_version(version) else {
        return Err(Error::specific(
            ErrorCode::Unavailable,
            format!("the gateway reports version {version:?}, which is not major.minor.patch"),
        ));
    };
    if found < MIN_GATEWAY_VERSION {
        let (major, minor, patch) = MIN_GATEWAY_VERSION;
        return Err(Error::specific(
            ErrorCode::Unavailable,
            format!(
                "the gateway is too old: it is {version}, and this client needs \
                 {major}.{minor}.{patch} or newer"
            ),
        ));
    }
    Ok(())
}

/// Reads `major.minor.patch`, ignoring a pre-release or build suffix.
fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use runvil_types::phrase;

    use super::*;

    fn valid_file() -> DiscoveryFile {
        DiscoveryFile {
            port: 8081,
            api_key: "key".to_owned(),
            pid: 4242,
            epoch: 1_757_000_000,
            version: "0.2.0".to_owned(),
            started_at: "2026-09-03T12:00:00Z".to_owned(),
        }
    }

    /// The JSON the Gateway would write for `file`. The type has no
    /// `Serialize`, because this client never writes the file.
    fn json_of(file: &DiscoveryFile) -> String {
        serde_json::json!({
            "port": file.port,
            "api_key": file.api_key,
            "pid": file.pid,
            "epoch": file.epoch,
            "version": file.version,
            "started_at": file.started_at,
        })
        .to_string()
    }

    #[test]
    fn the_run_dir_sits_under_the_profile_runvil_dir() {
        assert_eq!(
            run_dir(Path::new("home")),
            Path::new("home").join(".runvil").join("run")
        );
    }

    #[test]
    fn the_gateway_discovery_file_sits_in_the_run_dir() {
        let dir = Path::new("run");
        assert_eq!(
            gateway_discovery_file_path(dir),
            Path::new("run").join("gateway.json")
        );
    }

    #[test]
    fn debug_redacts_bearer_and_untrusted_metadata() {
        let secret = "capability-secret";
        let mut file = valid_file();
        file.api_key = secret.to_owned();
        file.version = format!("version-{secret}\r\n");
        file.started_at = format!("started-{secret}\t");

        let debug = format!("{file:?}");
        assert!(!debug.contains(secret), "debug output redacts the bearer");
        assert!(
            !debug.contains(['\r', '\n', '\t']),
            "untrusted metadata cannot inject debug output"
        );
        assert!(
            debug.contains(&file.port.to_string()),
            "the endpoint remains visible"
        );
    }

    #[test]
    fn unknown_fields_are_tolerated_for_forward_compatibility() {
        let json = r#"{"port":8081,"api_key":"k","pid":1,"epoch":0,"version":"0","started_at":"","future":true}"#;
        let file: DiscoveryFile = serde_json::from_str(json).expect("unknown fields ignored");
        assert_eq!(file.port, 8081);
    }

    #[test]
    fn validation_rejects_invalid_attach_fields() {
        let mut file = valid_file();
        assert_eq!(file.validation_error(), None);
        file.port = 0;
        assert_eq!(file.validation_error(), Some("port must not be 0"));
        file = valid_file();
        file.api_key.clear();
        assert_eq!(file.validation_error(), Some("api_key must not be empty"));
        file = valid_file();
        file.api_key = "key\r\ninjected: value".to_owned();
        assert_eq!(
            file.validation_error(),
            Some("api_key must not contain line breaks")
        );
        file = valid_file();
        file.pid = 0;
        assert_eq!(file.validation_error(), Some("pid must not be 0"));
    }

    #[test]
    fn read_returns_none_when_no_file_exists() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        assert_eq!(DiscoveryFile::read(dir.path()).expect("read"), None);
    }

    #[test]
    fn read_rejects_corrupt_json_and_keeps_the_json_cause_in_the_message() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("gateway.json");
        fs::write(&path, b"not json").expect("write fixture");
        let error = DiscoveryFile::read(dir.path()).expect_err("corrupt JSON must fail");
        let json_cause = serde_json::from_str::<DiscoveryFile>("not json")
            .expect_err("`not json` fails to parse")
            .to_string();
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert_eq!(
            error.prose,
            format!(
                "{}: parse {}",
                phrase(ErrorCode::Unavailable),
                path.display()
            )
        );
        assert!(
            error.message.contains(&json_cause) && !error.prose.contains(&json_cause),
            "the JSON cause belongs in the message only: {error:?}"
        );
    }

    #[test]
    fn read_rejects_an_invalid_file() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("gateway.json");
        let mut file = valid_file();
        file.port = 0;
        let json = json_of(&file);
        fs::write(&path, json).expect("write fixture");
        let error = DiscoveryFile::read(dir.path()).expect_err("an invalid file must fail");
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert_eq!(
            error.prose,
            format!(
                "{}: invalid gateway discovery file {}: port must not be 0",
                phrase(ErrorCode::Unavailable),
                path.display()
            )
        );
        assert_eq!(error.message, error.prose);
    }

    #[test]
    fn the_reader_parses_the_gateway_fixture() {
        let fixture = include_str!("../tests/fixtures/gateway.json");
        let file: DiscoveryFile = serde_json::from_str(fixture).expect("the fixture parses");
        assert_eq!(file.port, 52814);
        assert_eq!(file.api_key, "fixture-key");
        assert_eq!(file.pid, 4242);
        assert_eq!(file.epoch, 1_700_000_000);
        assert_eq!(file.version, "0.1.0");
        assert_eq!(file.started_at, "2023-11-14T22:13:20Z");
        assert_eq!(file.validation_error(), None);
        assert_eq!(file.local_addr(), "http://127.0.0.1:52814");
    }

    #[test]
    fn a_version_reads_as_major_minor_patch() {
        assert_eq!(parse_version("0.3.1"), Some((0, 3, 1)));
        assert_eq!(parse_version("1.22.333"), Some((1, 22, 333)));
        assert_eq!(parse_version("0.3.1-rc.1"), Some((0, 3, 1)));
        assert_eq!(parse_version("0.3.1+build.7"), Some((0, 3, 1)));
    }

    #[test]
    fn text_that_is_not_a_version_does_not_read() {
        for text in ["", "0.3", "0.3.1.2", "a.b.c", "0.3.x", "v0.3.1"] {
            assert_eq!(parse_version(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_minimum_version_and_newer_pass() {
        for version in ["0.3.0", "0.3.1", "0.4.0", "1.0.0", "0.3.0-rc.1"] {
            assert!(check_version(version).is_ok(), "{version}");
        }
    }

    #[test]
    fn an_older_gateway_is_refused_with_the_minimum_named() {
        let error = check_version("0.2.9").expect_err("0.2.9 is too old");
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert!(error.prose.contains("the gateway is too old: it is 0.2.9"));
        assert!(error.prose.ends_with("needs 0.3.0 or newer"));
    }

    #[test]
    fn a_version_that_is_not_three_numbers_is_refused() {
        let error = check_version("nightly").expect_err("not a version");
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert!(error.prose.contains("not major.minor.patch"));
    }
}
