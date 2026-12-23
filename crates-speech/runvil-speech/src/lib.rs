//! Live speech-to-text and a Realtime transcription client for Runvil applications.
//!
//! For local dictation, load a service with `Speech::local().load().await` and
//! start a take with `listen`. Each interim caption replaces the last one.
//! Call `session.finish().wait().await` to stop and get the final transcript.
//!
//! The default `microphone` feature adds FFmpeg capture and replay to `local`.
//! The `local` feature provides PCM16, batch and Realtime transcription. The
//! `client` feature provides the WebSocket client. The optional `doctor`
//! feature enables `local` and builds the `runvil-speech-doctor` diagnostic tool.

#[cfg(feature = "local")]
mod admission;
#[cfg(feature = "local")]
mod audio;
#[cfg(feature = "local")]
mod batch;
#[cfg(feature = "client")]
pub mod client;
#[cfg(feature = "local")]
mod config;
#[cfg(feature = "local")]
mod endpoint;
#[cfg(feature = "local")]
mod error;
#[cfg(feature = "local")]
mod generation;
#[cfg(feature = "local")]
mod guidance;
#[cfg(feature = "local")]
mod live;
#[cfg(feature = "local")]
mod model;
#[cfg(feature = "local")]
mod realtime;
#[cfg(feature = "local")]
mod segment;
#[cfg(feature = "local")]
mod service;
#[cfg(feature = "local")]
mod status;
#[cfg(feature = "local")]
mod take;
#[cfg(all(test, feature = "local", not(feature = "test-fixtures")))]
mod test_fixtures;
#[cfg(feature = "test-fixtures")]
pub mod test_fixtures;

#[cfg(feature = "local")]
pub use config::{SpeechConfig, SpeechModel, SpeechTuning};
#[cfg(feature = "local")]
pub use endpoint::SpeechEndpoint;
#[cfg(feature = "local")]
pub(crate) use error::SpeechError;
#[cfg(feature = "microphone")]
pub use live::Microphone;
#[cfg(feature = "local")]
pub use live::{Finalizing, Listening, LocalOptions, Session, Speech, Transcript};
#[cfg(feature = "local")]
pub use model::{REALTIME_TRANSCRIBE_MODEL, SpeechModelInfo};
#[cfg(feature = "local")]
pub use realtime::{RealtimeInput, RealtimeSession};
#[cfg(feature = "local")]
pub use runvil_speech_assets as assets;
pub use runvil_types::{Error, ErrorCode, ErrorFact, SourceLoc};
#[cfg(feature = "local")]
pub use service::{Ready, SpeechService, Unloaded};
#[cfg(feature = "local")]
pub use status::SpeechStatus;

#[cfg(all(test, miri, feature = "local"))]
mod miri_tests {
    use super::SpeechEndpoint;

    #[test]
    fn miri_facade_target_executes_without_native_route_fixtures() {
        let service = SpeechEndpoint::new();
        assert!(!service.status().ready());
    }
}
