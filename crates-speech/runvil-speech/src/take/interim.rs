//! The audio window an interim decode reads, and the interim transcript
//! snapshot split into finalized, agreed, and tentative parts with the
//! finalized range behind its finalized part.

use runvil_speech_engine::EnginePolicy;
use std::sync::Arc;

use super::pcm::RetainedPcm;
use super::{Take, TakeState};
use crate::audio::AudioError;

/// Silence an interim window keeps after the last speech, 100 ms: long
/// enough for whisper to end a sentence with its punctuation.
pub(crate) const SPEECH_TAIL_SAMPLES: u64 = (EnginePolicy::SAMPLE_RATE / 10) as u64;

#[derive(Debug)]
pub(crate) struct InterimAudioWindow {
    pub(crate) samples: RetainedPcm,
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) segment_start: u64,
}

impl Take {
    /// The open segment's audio up to the earlier of the buffer end and the
    /// speech tail, at most `window_samples` long. Before any speech, or once
    /// the segment starts past the speech tail, the window is empty at the
    /// segment start.
    #[cfg(test)]
    pub(crate) fn interim_window(
        &self,
        window_samples: usize,
    ) -> Result<InterimAudioWindow, AudioError> {
        self.copy_window(window_samples, 0, None)
            .map(|window| window.unwrap_or_else(|| unreachable!("unfiltered window")))
    }

    pub(crate) fn next_interim_window(
        &self,
        window_samples: usize,
        last_end: Option<u64>,
    ) -> Result<Option<InterimAudioWindow>, AudioError> {
        self.copy_window(
            window_samples,
            EnginePolicy::MIN_WINDOW_SAMPLES as u64,
            last_end,
        )
    }

    fn copy_window(
        &self,
        window_samples: usize,
        minimum: u64,
        last_end: Option<u64>,
    ) -> Result<Option<InterimAudioWindow>, AudioError> {
        let (segment_start, speech_end) = {
            let segmenter = TakeState::lock(&self.state.segmenter);
            (segmenter.consumed(), segmenter.speech_end())
        };
        let tail_end = speech_end.map_or(0, |end| end.saturating_add(SPEECH_TAIL_SAMPLES));
        let buffer = TakeState::lock(&self.state.buffer);
        let end = buffer.end().min(tail_end).max(segment_start);
        let start = segment_start
            .max(end.saturating_sub(u64::try_from(window_samples).unwrap_or(u64::MAX)));
        if end - start < minimum || last_end.is_some_and(|previous| end <= previous) {
            return Ok(None);
        }
        Ok(Some(InterimAudioWindow {
            samples: buffer.copy_interim(start..end)?,
            start,
            end,
            segment_start,
        }))
    }
}

/// The count of final outcomes applied to the take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FinalizedRange {
    pub(crate) seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InterimSnapshot {
    finalized: Arc<String>,
    agreed: String,
    tentative: String,
}

impl InterimSnapshot {
    pub(super) fn new(finalized: Arc<String>, agreed: String, tentative: String) -> Self {
        Self {
            finalized,
            agreed,
            tentative,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.finalized.is_empty() && self.agreed.is_empty() && self.tentative.is_empty()
    }

    pub(crate) fn stable_parts(&self) -> (&str, &str) {
        (&self.finalized, &self.agreed)
    }

    pub(crate) fn into_parts(self) -> (String, String, String, String) {
        let finalized = Arc::unwrap_or_clone(self.finalized);
        let transcript = format!("{finalized}{}{}", self.agreed, self.tentative);
        (transcript, finalized, self.agreed, self.tentative)
    }
}

#[cfg(test)]
#[path = "interim-tests.rs"]
mod tests;
