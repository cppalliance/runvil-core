use super::route::Incoming;
use super::wire::{ClientEvent, ServerEvent, SessionPatch, parse_client_value};
use std::borrow::Cow;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{Error, ErrorCode, ErrorFact};

/// A failure admitting a live transcription session.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum OpenSessionError {
    /// The service needs an active interim and final model pair.
    #[error("live speech transcription is unavailable")]
    Unavailable,
    /// All live session slots are occupied.
    #[error("live speech transcription is at capacity")]
    AtCapacity,
    /// Session scheduling needs an active Tokio runtime.
    #[error("opening a live speech session requires a Tokio runtime")]
    NoRuntime(#[source] tokio::runtime::TryCurrentError),
}

impl From<OpenSessionError> for Error {
    fn from(error: OpenSessionError) -> Self {
        let code = match error {
            OpenSessionError::Unavailable => ErrorCode::Unavailable,
            OpenSessionError::AtCapacity => ErrorCode::Overloaded,
            OpenSessionError::NoRuntime(_) => ErrorCode::RequirementsUnmet,
        };
        let message = error.to_string();
        Self::new(code, &message, &message).with_cause(&error)
    }
}

/// An in-process live transcription session. Events have the same JSON
/// representation as the Realtime WebSocket API. Read events while streaming
/// audio, since both directions use bounded queues. Use [`Self::input`] to
/// feed audio from a separate task. A successful send only queues a command.
/// Read [`Self::next_event`] for validation errors and transcription results.
#[derive(Debug)]
pub struct RealtimeSession {
    input: RealtimeInput,
    events: mpsc::Receiver<ServerEvent>,
}

impl Drop for RealtimeSession {
    fn drop(&mut self) {
        // The route may still own the queue during a blocking append.
        self.input.closed.cancel();
    }
}

impl RealtimeSession {
    pub(super) fn new(
        commands: mpsc::Sender<Incoming>,
        events: mpsc::Receiver<ServerEvent>,
    ) -> Self {
        Self {
            input: RealtimeInput {
                commands,
                closed: CancellationToken::new(),
            },
            events,
        }
    }

    /// Returns an input handle for a producer task. Dropping the session
    /// closes all its input handles.
    #[must_use]
    pub fn input(&self) -> RealtimeInput {
        self.input.clone()
    }

    /// Queues a Realtime JSON event.
    ///
    /// # Errors
    /// See [`RealtimeInput::send`].
    pub async fn send(&self, event: serde_json::Value) -> Result<(), Error> {
        self.input.send(event).await
    }

    /// Queues up to 30 seconds of mono 24 kHz PCM16.
    ///
    /// # Errors
    /// See [`RealtimeInput::append_pcm16`].
    pub async fn append_pcm16(&self, samples: &[i16]) -> Result<(), Error> {
        self.input.append_pcm16(samples).await
    }

    /// Queues an owned chunk of mono 24 kHz PCM16.
    ///
    /// # Errors
    /// See [`RealtimeInput::append_pcm16_owned`].
    pub async fn append_pcm16_owned(&self, samples: Vec<i16>) -> Result<(), Error> {
        self.input.append_pcm16_owned(samples).await
    }

    /// Queues a request to finalize the current take.
    ///
    /// # Errors
    /// Returns an error if the session has ended.
    pub async fn commit(&self) -> Result<(), Error> {
        self.input.commit().await
    }

    /// Queues a request to discard the current uncommitted take.
    ///
    /// # Errors
    /// Returns an error if the session has ended.
    pub async fn clear(&self) -> Result<(), Error> {
        self.input.clear().await
    }

    /// Reads the next transcript, session, or error event. Returns `None`
    /// when the service ends the session or shuts down.
    pub async fn next_event(&mut self) -> Option<serde_json::Value> {
        serde_json::to_value(self.events.recv().await?).ok()
    }

    pub(crate) async fn enable_captions(&self) -> Result<(), Error> {
        self.input
            .reserve()
            .await?
            .send(Incoming::Event(Ok(ClientEvent::SessionUpdate {
                event_id: None,
                patch: SessionPatch::captions(),
            })));
        Ok(())
    }

    pub(crate) async fn next_transcript(&mut self) -> Result<crate::Transcript, Error> {
        use crate::Transcript;
        loop {
            match self.events.recv().await.ok_or_else(closed)? {
                ServerEvent::TranscriptionHypothesis { transcript, .. } => {
                    return Ok(Transcript::Interim(transcript));
                }
                ServerEvent::TranscriptionCompleted { transcript, .. } => {
                    return Ok(Transcript::Final(transcript));
                }
                ServerEvent::Error { error, .. }
                | ServerEvent::TranscriptionFailed { error, .. } => {
                    return Err(error.into());
                }
                ServerEvent::SessionCreated { .. }
                | ServerEvent::SessionUpdated { .. }
                | ServerEvent::InputCommitted { .. }
                | ServerEvent::ItemCreated { .. }
                | ServerEvent::InputCleared { .. }
                | ServerEvent::TranscriptionDelta { .. } => {}
            }
        }
    }
}

/// A cloneable input handle for a [`RealtimeSession`]. Keep reading that
/// session's events while sending. Success means the command was queued.
#[derive(Clone, Debug)]
pub struct RealtimeInput {
    commands: mpsc::Sender<Incoming>,
    closed: CancellationToken,
}

impl RealtimeInput {
    async fn reserve(&self) -> Result<mpsc::Permit<'_, Incoming>, Error> {
        tokio::select! {
            biased;
            () = self.closed.cancelled() => Err(closed()),
            permit = self.commands.reserve() => permit.map_err(|_| closed()),
        }
    }

    /// Submits a Realtime client event such as `input_audio_buffer.append`.
    /// Audio is base64-encoded little-endian PCM16 at 24 kHz, mono.
    /// Each serialized local event is limited to 2 MiB.
    ///
    /// # Errors
    /// Returns an error if the session ended or the event is too large.
    pub async fn send(&self, event: serde_json::Value) -> Result<(), Error> {
        // Room for 30 seconds of Base64 PCM plus the event envelope.
        const MAX_EVENT_BYTES: usize = 2 * 1024 * 1024;
        let permit = self.reserve().await?;
        if serde_json::to_writer(RemainingBytes(MAX_EVENT_BYTES), &event).is_err() {
            let mut error = Error::new(
                ErrorCode::InvalidValue,
                "Live speech input event is too large",
                "Split audio into smaller chunks.",
            );
            error.facts.insert(ErrorFact::Limit, MAX_EVENT_BYTES.into());
            return Err(error);
        }
        permit.send(Incoming::Event(parse_client_value(event)));
        Ok(())
    }

    /// Appends up to 30 seconds of mono 24 kHz PCM16 to the current take.
    ///
    /// # Errors
    /// Returns an error when the chunk is too large or the session has ended.
    pub async fn append_pcm16(&self, samples: &[i16]) -> Result<(), Error> {
        self.append(Cow::Borrowed(samples)).await
    }

    /// Transfers a chunk without copying its samples into a second buffer.
    ///
    /// # Errors
    /// Returns an error for more than 30 seconds of mono 24 kHz PCM16
    /// or when the session has ended.
    pub async fn append_pcm16_owned(&self, samples: Vec<i16>) -> Result<(), Error> {
        self.append(Cow::Owned(samples)).await
    }

    async fn append(&self, samples: Cow<'_, [i16]>) -> Result<(), Error> {
        let max_samples = crate::audio::MAX_BUFFERED_AUDIO_BYTES / size_of::<i16>();
        if samples.len() > max_samples {
            let mut error = Error::new(
                ErrorCode::InvalidValue,
                "Speech PCM chunk is too large",
                "Split audio into smaller chunks.",
            );
            error.facts.insert(ErrorFact::Limit, max_samples.into());
            return Err(error);
        }
        let permit = self.reserve().await?;
        let mut samples = samples.into_owned();
        if samples.capacity() > max_samples {
            samples.shrink_to_fit();
        }
        permit.send(Incoming::Pcm(samples));
        Ok(())
    }

    /// Requests a final transcript for the current take.
    ///
    /// # Errors
    /// Returns an error if the session has ended.
    pub async fn commit(&self) -> Result<(), Error> {
        self.reserve()
            .await?
            .send(Incoming::Event(Ok(ClientEvent::Commit { event_id: None })));
        Ok(())
    }

    /// Discards the current uncommitted take.
    ///
    /// # Errors
    /// Returns an error if the session has ended.
    pub async fn clear(&self) -> Result<(), Error> {
        self.reserve()
            .await?
            .send(Incoming::Event(Ok(ClientEvent::Clear { event_id: None })));
        Ok(())
    }
}

// Measure the JSON envelope without allocating a second copy of the audio.
struct RemainingBytes(usize);

impl std::io::Write for RemainingBytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(bytes.len())
            .ok_or(std::io::ErrorKind::WriteZero)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn closed() -> Error {
    Error::new(
        ErrorCode::ScopeEnded,
        "Live speech session closed",
        "Open a new speech session.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dropping_a_session_closes_its_inputs_before_the_route_runs_again() {
        let (commands, mut queue) = mpsc::channel(1);
        let (_outgoing, events) = mpsc::channel(1);
        let session = RealtimeSession::new(commands, events);
        let input = session.input();
        input.commit().await.expect("fill queue");
        let blocked = input.clear();
        tokio::pin!(blocked);
        assert!(futures_util::poll!(&mut blocked).is_pending());

        drop(session);
        // The route still owns the queue and may be busy in a blocking append.
        let result = futures_util::poll!(&mut blocked);
        assert!(
            matches!(result, std::task::Poll::Ready(Err(error)) if error.code == ErrorCode::ScopeEnded)
        );
        queue.try_recv().expect("original commit");
        let assert_closed = |result: Result<(), Error>| {
            assert_eq!(
                result.expect_err("session dropped").code,
                ErrorCode::ScopeEnded
            );
        };
        assert_closed(input.append_pcm16(&[1]).await);
        assert_closed(input.send(serde_json::Value::Null).await);
        assert_closed(input.commit().await);
        assert_closed(input.clear().await);
        assert!(queue.is_empty());
    }

    #[tokio::test]
    async fn owned_pcm_moves_through_the_queue_and_limits_apply_before_enqueue() {
        let (commands, mut queue) = mpsc::channel(1);
        let input = RealtimeInput {
            commands,
            closed: CancellationToken::new(),
        };
        let samples = vec![17; 2400];
        let ptr = samples.as_ptr();
        input.append_pcm16_owned(samples).await.expect("send");
        let Some(Incoming::Pcm(received)) = queue.recv().await else {
            panic!("expected PCM");
        };
        assert_eq!(received.as_ptr(), ptr);
        let error = input
            .append_pcm16_owned(vec![0; 720_001])
            .await
            .expect_err("chunk limit");
        assert_eq!(error.code, ErrorCode::InvalidValue);
        let error = input
            .send(serde_json::Value::String("\n".repeat(1024 * 1024)))
            .await
            .expect_err("escaped JSON exceeds limit");
        assert_eq!(error.code, ErrorCode::InvalidValue);
        assert!(queue.is_empty());
    }
}
