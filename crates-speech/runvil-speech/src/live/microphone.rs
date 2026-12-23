//! FFmpeg adapter for microphones and real-time file playback.

use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::oneshot;

use super::{Listening, Session, Speech, session::pump};
use crate::{Error, ErrorCode, ErrorFact, Ready, RealtimeInput};

/// A platform audio source. Capture begins only when [`Speech::listen`] is called.
#[derive(Debug, Clone)]
pub struct Microphone {
    format: &'static str,
    source: String,
}

impl Microphone {
    /// Selects the default PulseAudio (Linux) or AVFoundation (macOS) source.
    ///
    /// # Errors
    /// DirectShow requires a name on Windows. Other platforms are unsupported.
    pub fn default_input() -> Result<Self, Error> {
        if cfg!(windows) {
            return Err(Error::new(
                ErrorCode::RequirementsUnmet,
                "DirectShow requires a microphone name",
                "Use Microphone::named with a device from ffmpeg -list_devices true -f dshow -i dummy.",
            ));
        }
        Self::named("default")
    }

    /// Selects a PulseAudio source, AVFoundation audio index, or DirectShow device name.
    ///
    /// # Errors
    /// Rejects empty or NUL-containing names and unsupported platforms.
    pub fn named(name: &str) -> Result<Self, Error> {
        if name.trim().is_empty() || name.contains('\0') {
            return Err(Error::new(
                ErrorCode::InvalidValue,
                "Invalid microphone name",
                "Supply a nonempty microphone name without NUL characters.",
            ));
        }
        let (format, source) = match std::env::consts::OS {
            "linux" => ("pulse", name.to_owned()),
            "macos" => ("avfoundation", format!(":{name}")),
            "windows" => ("dshow", format!("audio={name}")),
            _ => {
                return Err(Error::new(
                    ErrorCode::Unsupported,
                    "Unsupported microphone platform",
                    "Provide a PCM16 stream instead.",
                ));
            }
        };
        Ok(Self { format, source })
    }
}

impl Speech<Ready> {
    /// Starts a single microphone take. Use [`Session::finish`] to stop.
    ///
    /// # Errors
    /// Returns session admission and FFmpeg startup failures. Device errors
    /// after process startup are delivered by [`Session::next`].
    pub async fn listen(&self, microphone: Microphone) -> Result<Session<Listening>, Error> {
        let mut command = ffmpeg();
        command.args(["-f", microphone.format, "-i", &microphone.source]);
        self.capture(command).await
    }

    /// Plays a local recording into the same recognizer at its original speed.
    /// The session automatically finalizes when the recording ends.
    ///
    /// # Errors
    /// Returns invalid path, session admission and FFmpeg startup errors.
    pub async fn replay(&self, path: impl AsRef<Path>) -> Result<Session<Listening>, Error> {
        let path = path.as_ref();
        if !tokio::fs::metadata(path)
            .await
            .is_ok_and(|meta| meta.is_file())
        {
            let mut error = Error::new(
                ErrorCode::InvalidPath,
                "Cannot open recording",
                "Supply a local audio file.",
            );
            error
                .facts
                .insert(ErrorFact::Path, path.display().to_string().into());
            return Err(error);
        }
        let mut command = ffmpeg();
        command
            .args(["-re", "-protocol_whitelist", "file", "-i"])
            .arg(path);
        self.capture(command).await
    }

    async fn capture(&self, mut command: Command) -> Result<Session<Listening>, Error> {
        let session = self.open_take().await?;
        let mut child = command
            .args(["-ac", "1", "-ar", "24000", "-f", "s16le", "pipe:1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|cause| {
                Error::new(
                    ErrorCode::RequirementsUnmet,
                    "Cannot start FFmpeg",
                    "Install ffmpeg on PATH.",
                )
                .with_cause(&cause)
            })?;
        let audio = child.stdout.take().ok_or_else(|| {
            Error::new(
                ErrorCode::Internal,
                "Missing FFmpeg audio pipe",
                "Could not start audio capture.",
            )
        })?;
        Ok(Session::start(session, |input, stop| {
            record(child, audio, input, stop)
        }))
    }
}

fn ffmpeg() -> Command {
    let mut command = Command::new("ffmpeg");
    command.args(["-hide_banner", "-loglevel", "error"]);
    command
}

async fn record(
    mut child: Child,
    audio: ChildStdout,
    input: RealtimeInput,
    stop: oneshot::Receiver<()>,
) -> Result<(), Error> {
    // Keep the same pump alive across stop so split samples and backpressured
    // appends survive the request to flush FFmpeg's resampler.
    let mut stream = std::pin::pin!(pump(audio, input, std::future::pending::<()>()));
    tokio::select! {
        result = &mut stream => result?,
        _ = stop => {
            if let Some(mut control) = child.stdin.take()
                && let Err(cause) = control.write_all(b"q").await
                && cause.kind() != io::ErrorKind::BrokenPipe
            {
                return Err(capture_error(&cause));
            }
            tokio::time::timeout(Duration::from_secs(10), stream).await.map_err(|_| {
                Error::new(ErrorCode::Timeout, "FFmpeg did not stop", "Check the capture device.")
            })??;
        }
    }
    let status = child.wait().await.map_err(|cause| capture_error(&cause))?;
    if !status.success() {
        return Err(Error::new(
            ErrorCode::Io,
            format!("FFmpeg exited with {status}"),
            "Check your microphone or recording and FFmpeg audio support.",
        ));
    }
    Ok(())
}

fn capture_error(cause: &io::Error) -> Error {
    Error::new(
        ErrorCode::Io,
        "FFmpeg capture failed",
        "Check the audio source.",
    )
    .with_cause(cause)
}
