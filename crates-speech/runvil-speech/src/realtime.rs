//! A live session owns a background clock and an independent take sequence.

mod driver;
mod input;
mod item;
mod registry;
mod result_mailbox;
mod session;

use crate::Error;
use crate::audio::{self, AudioError};
use crate::generation::GenerationLease;
use driver::{Command, Events};
pub(crate) use registry::SessionRegistry;
pub(crate) use session::Session;
use session::SessionError;
use std::fmt;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
#[cfg(feature = "test-fixtures")]
pub(crate) use {input::UncommittedInput, item::CommitReceipt, result_mailbox::ItemResult};

/// Opaque identity, unique within one session. The first accepted append
/// assigns it, and commit preserves it through the terminal event.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
#[cfg_attr(feature = "test-fixtures", derive(serde::Serialize))]
pub struct TakeId(pub(crate) String);

impl TakeId {
    /// The session-local identifier as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TakeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A complete replacement for the current take's displayed text.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "test-fixtures", derive(serde::Serialize))]
pub struct Hypothesis {
    /// Take that produced this snapshot.
    #[cfg_attr(feature = "test-fixtures", serde(rename = "item_id"))]
    pub take: TakeId,
    /// Advances when the snapshot changes. A new window can repeat a revision.
    pub revision: u64,
    /// Milliseconds from take start to the decoded window's start.
    pub audio_start_ms: u64,
    /// Milliseconds from take start to the decoded window's exclusive end.
    pub audio_end_ms: u64,
    /// Exact concatenation of `finalized`, `agreed` and `tentative`.
    pub transcript: String,
    /// Prefix settled by the final decoder.
    pub finalized: String,
    /// Prefix of the remaining text protected during interim revisions.
    pub agreed: String,
    /// Entire revisable suffix, including its original whitespace.
    pub tentative: String,
}

/// A live update or the single terminal result of a committed take.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Replace the current hypothesis for the identified take.
    Hypothesis(Hypothesis),
    /// Replace interim text with this authoritative transcript.
    Completed {
        /// Committed take.
        take: TakeId,
        /// Final text, possibly empty for silence.
        transcript: String,
        /// Duration of the accepted input audio in seconds.
        seconds: f64,
    },
    /// This committed take failed. Other takes can continue.
    Failed {
        /// Committed take.
        take: TakeId,
        /// Detector or transcription failure.
        message: String,
    },
}

impl From<SessionError> for Error {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::NoInput => Self::NoInput,
            SessionError::Audio(AudioError::CommitTooShort { minimum_ms }) => {
                Self::TooShort { minimum_ms }
            }
            SessionError::CommittedItemsAtCapacity
            | SessionError::CancelJoinAtCapacity
            | SessionError::Audio(AudioError::BufferTooLong { .. }) => {
                Self::Capacity(Box::new(error))
            }
            SessionError::GenerationUnavailable => Self::Closed,
            other => Self::Session(Box::new(other)),
        }
    }
}

/// Live mono PCM16 transcription. Continue receiving during capture pauses.
/// Dropping the session cancels its pending work, including committed takes.
#[derive(Debug)]
pub struct LiveSession {
    commands: mpsc::Sender<Command>,
    events: Events,
    driver: JoinHandle<()>,
}

impl LiveSession {
    pub(crate) fn open(
        sessions: &SessionRegistry,
        lease: GenerationLease,
        prompt: &str,
    ) -> Result<Self, Error> {
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|e| Error::Session(Box::new(e)))?;
        let registration = sessions
            .register()
            .map_err(|error| Error::Capacity(Box::new(error)))?;
        let mut session = Session::new(registration, Some(lease.clone()));
        session.set_prompt(prompt);
        let (commands, receiver) = mpsc::channel(1);
        let (outbox, events) = driver::events();
        let driver = runtime.spawn(driver::run(session, lease, receiver, outbox));
        Ok(Self {
            commands,
            events,
            driver,
        })
    }

    async fn request<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<Result<T, Error>>) -> Command,
    ) -> Result<T, Error> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(command(tx))
            .await
            .map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }

    /// Append 24 kHz mono PCM16 samples and return their take.
    /// Await each command to completion before issuing another.
    ///
    /// # Errors
    /// A capacity failure leaves this entire chunk unaccepted. Commit the
    /// accepted audio or make room by consuming events. A failed take can
    /// still be committed to obtain its terminal failure, or cleared.
    pub async fn append(&mut self, samples: &[i16]) -> Result<TakeId, Error> {
        let bytes = std::mem::size_of_val(samples);
        if bytes > audio::MAX_BUFFERED_AUDIO_BYTES {
            return Err(Error::Capacity(Box::new(audio::buffer_too_long(0, bytes))));
        }
        self.request(|reply| Command::Append(samples.to_vec(), reply))
            .await
    }

    /// Seal the current take. Append to start the next take immediately.
    /// Match results by ID because finalizations can finish out of order.
    ///
    /// # Errors
    /// Empty, short, or capacity-limited input stays available for retry.
    pub async fn commit(&mut self) -> Result<TakeId, Error> {
        self.request(Command::Commit).await
    }

    /// Discard only the uncommitted take and its pending hypotheses.
    ///
    /// # Errors
    /// A full cancellation queue preserves the take for retry.
    pub async fn clear(&mut self) -> Result<(), Error> {
        self.request(Command::Clear).await
    }

    /// Wait for the next event. This operation is cancellation-safe in
    /// `tokio::select!`; the session clock runs independently of this future.
    ///
    /// # Errors
    /// Reports an interim or driver failure, or [`Error::Closed`] on shutdown.
    pub async fn recv(&mut self) -> Result<Event, Error> {
        self.events.recv().await
    }
}

impl Drop for LiveSession {
    fn drop(&mut self) {
        self.driver.abort();
    }
}
