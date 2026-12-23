//! A Whisper model factory that records every decode it runs.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use runvil_speech_backend_whisper::WhisperModelFactory;
use runvil_speech_engine::{
    DecodeMode, DecodeOutput, DecodeRequest, Decoder, ModelFactory, TranscribeError,
};

#[derive(Debug)]
pub(crate) struct Decode {
    pub(crate) mode: DecodeMode,
    pub(crate) samples: u64,
    pub(crate) forced: bool,
    pub(crate) has_history: bool,
    pub(crate) guided: bool,
    pub(crate) text: String,
    pub(crate) wall: Duration,
}

pub(crate) type Decodes = Arc<Mutex<Vec<Decode>>>;

/// Removes and returns every decode recorded so far.
pub(crate) fn take_decodes(decodes: &Decodes) -> Vec<Decode> {
    std::mem::take(&mut *decodes.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Wraps the Whisper factory so every decode records its raw output.
#[derive(Debug)]
pub(crate) struct RecordingFactory {
    pub(crate) inner: WhisperModelFactory,
    pub(crate) decodes: Decodes,
}

impl ModelFactory for RecordingFactory {
    fn create(&self, mode: DecodeMode) -> Result<Option<Box<dyn Decoder>>, TranscribeError> {
        let decodes = Arc::clone(&self.decodes);
        Ok(self
            .inner
            .create(mode)?
            .map(|inner| Box::new(RecordingDecoder { inner, decodes }) as Box<dyn Decoder>))
    }
}

struct RecordingDecoder {
    inner: Box<dyn Decoder>,
    decodes: Decodes,
}

impl Decoder for RecordingDecoder {
    fn decode(&mut self, request: DecodeRequest) -> Result<DecodeOutput, TranscribeError> {
        let mode = request.mode();
        let samples = u64::try_from(request.samples().len()).unwrap_or(u64::MAX);
        let forced = request.is_forced_window();
        let has_history = !request.finalized().is_empty();
        let guided = !request.guidance().is_empty();
        let started = Instant::now();
        let output = self.inner.decode(request)?;
        let wall = started.elapsed();
        self.decodes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Decode {
                mode,
                samples,
                forced,
                has_history,
                guided,
                text: output.text().to_owned(),
                wall,
            });
        Ok(output)
    }
}
