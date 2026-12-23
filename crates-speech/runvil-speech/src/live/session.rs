//! Typed, single-take view of the local session.

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{oneshot, watch};

use crate::{Error, ErrorCode, RealtimeInput, RealtimeSession};

/// A snapshot of the entire take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transcript {
    /// Replaces the previous live caption.
    Interim(String),
    /// Authoritative text, possibly empty for silence. Ends the take.
    Final(String),
}

/// The source is feeding audio or will finish automatically at EOF.
#[derive(Debug)]
pub struct Listening {
    stop: oneshot::Sender<()>,
}

/// Capture has been asked to stop. The decoder is finishing this take.
#[derive(Debug)]
pub struct Finalizing;

type Updates = watch::Receiver<Option<Result<Transcript, Error>>>;

/// A single take. Dropping the session releases the audio source and discards
/// any outstanding result. [`Session::finish`] consumes the stop capability.
#[derive(Debug)]
#[must_use = "dropping a session cancels the take"]
pub struct Session<State> {
    state: State,
    updates: Option<Updates>,
}

impl Session<Listening> {
    pub(super) fn from_reader(
        session: RealtimeSession,
        reader: impl AsyncRead + Unpin + Send + 'static,
    ) -> Self {
        Self::start(session, |input, stop| pump(reader, input, stop))
    }

    pub(super) fn start<F>(
        mut session: RealtimeSession,
        capture: impl FnOnce(RealtimeInput, oneshot::Receiver<()>) -> F,
    ) -> Self
    where
        F: Future<Output = Result<(), Error>> + Send + 'static,
    {
        let (stop, stopped) = oneshot::channel();
        let (tx, updates) = watch::channel(None);
        let input = session.input();
        let capture = capture(input.clone(), stopped);
        tokio::spawn(async move {
            // Drain events even when the caller is slow. A newer snapshot
            // supersedes an unread interim, but never a final or an error.
            let produce = async {
                capture.await?;
                input.commit().await
            };
            let receive = async {
                loop {
                    match session.next_transcript().await? {
                        event @ Transcript::Interim(_) => {
                            tx.send_replace(Some(Ok(event)));
                        }
                        event @ Transcript::Final(_) => return Ok(event),
                    }
                }
            };
            tokio::select! {
                biased;
                () = tx.closed() => {}
                result = async { tokio::try_join!(produce, receive) } => {
                    tx.send_replace(Some(result.map(|((), event)| event)));
                }
            }
        });
        Self {
            state: Listening { stop },
            updates: Some(updates),
        }
    }

    /// Requests a graceful stop and one final transcription. EOF also commits
    /// automatically, so racing EOF with this call cannot double-commit.
    pub fn finish(self) -> Session<Finalizing> {
        let _ = self.state.stop.send(());
        Session {
            state: Finalizing,
            updates: self.updates,
        }
    }
}

impl<State> Session<State> {
    /// Waits for a new caption. Slow readers may skip superseded interims.
    /// Returns `None` after the final transcript or a terminal error.
    /// Safe to cancel in `tokio::select!`.
    ///
    /// # Errors
    /// Returns capture, transcription or premature session closure errors.
    pub async fn next(&mut self) -> Result<Option<Transcript>, Error> {
        let Some(updates) = &mut self.updates else {
            return Ok(None);
        };
        let result = match updates.changed().await {
            Ok(()) => updates.borrow_and_update().clone().ok_or_else(closed)?,
            Err(_) => Err(closed()),
        };
        if !matches!(result, Ok(Transcript::Interim(_))) {
            self.updates = None;
        }
        result.map(Some)
    }
}

impl Session<Finalizing> {
    /// Skips remaining interims and returns the final transcript.
    ///
    /// # Errors
    /// Returns any capture or transcription failure, or an error if the
    /// terminal event was already consumed.
    pub async fn wait(mut self) -> Result<String, Error> {
        while let Some(event) = self.next().await? {
            if let Transcript::Final(text) = event {
                return Ok(text);
            }
        }
        Err(closed())
    }
}

fn closed() -> Error {
    Error::new(
        ErrorCode::ScopeEnded,
        "No final transcript remains",
        "Start a new speech session.",
    )
}

/// Read at most 100 ms per append, retaining a split sample across reads.
pub(super) async fn pump(
    mut audio: impl AsyncRead + Unpin,
    input: RealtimeInput,
    stop: impl Future,
) -> Result<(), Error> {
    let mut stop = std::pin::pin!(stop);
    let mut bytes = [0; 4800];
    let mut held = 0;
    loop {
        // Interrupt only a read. Once consumed, complete samples must reach
        // the decoder even if its queue is full when the caller stops.
        let count = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            read = audio.read(&mut bytes[held..]) => read.map_err(|cause| {
                Error::new(ErrorCode::Io, "Read PCM16 audio", "Check the audio source.")
                    .with_cause(&cause)
            })?,
        };
        if count == 0 {
            return if held == 0 {
                Ok(())
            } else {
                Err(Error::new(
                    ErrorCode::InvalidValue,
                    "Incomplete PCM16 sample",
                    "Supply whole 16-bit samples.",
                ))
            };
        }
        let (pairs, tail) = bytes[..held + count].as_chunks::<2>();
        if !pairs.is_empty() {
            let samples = pairs.iter().copied().map(i16::from_le_bytes).collect();
            input.append_pcm16_owned(samples).await?;
        }
        held = tail.len();
        if let [low] = tail {
            bytes[0] = *low;
        }
    }
}
