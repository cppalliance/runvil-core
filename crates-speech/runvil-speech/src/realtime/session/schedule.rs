//! Interim decode scheduling and hypothesis revisions.

use crate::{Hypothesis, TakeId};

use super::{Session, SessionError};
use crate::audio::AudioError;
use crate::realtime::result_mailbox::{ItemFailure, ItemResult};
use crate::realtime::session::state::InterimTaskOutput;
use crate::take::{FinalizedRange, InterimSnapshot};
use speech_engine::{DecodeMode, DecodeRequest, EnginePolicy, TranscribeError};
impl Session {
    pub(crate) fn schedule_interim(&mut self) -> Result<(), SessionError> {
        if self.interim_task.is_some() {
            self.missed_interim_tick = true;
            return Ok(());
        }
        // A commit or clear retires the task without a catch-up, so the next
        // attempt that finds none in flight retires the flag.
        self.missed_interim_tick = false;
        let Some(input) = self.input.as_ref() else {
            return Ok(());
        };
        let engine = self
            .engine
            .as_ref()
            .ok_or(SessionError::GenerationUnavailable)?;
        let window = match input.take().interim_window(engine.window_samples()) {
            Ok(window) => window,
            Err(AudioError::BufferTooLong { .. }) => {
                // The caption's copy of the window does not fit the take's PCM
                // budget. The next tick tries again, and a commit still
                // transcribes the retained audio.
                tracing::debug!(
                    item_id = %input.item_id(),
                    "skipped an interim tick: the PCM budget cannot hold the caption window"
                );
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };
        if window.samples.len() < EnginePolicy::MIN_WINDOW_SAMPLES
            || self.last_interim_end.is_some_and(|end| window.end <= end)
        {
            return Ok(());
        }
        let engine = engine.clone();
        let item_id = input.item_id().to_owned();
        let guidance = input.take().guidance().to_vec();
        let finalized = input.take().finalized();
        let epoch = self.begin_interim()?;
        self.last_interim_end = Some(window.end);
        let (samples, samples_owner) = window.samples.into_decode();
        self.interim_task = Some(tokio::spawn(async move {
            let request = DecodeRequest::new(DecodeMode::Interim, samples, guidance, finalized)
                .with_lifetime_guard(samples_owner);
            let transcript = engine.decode(request).await;
            InterimTaskOutput::Decode {
                epoch,
                item_id,
                segment_start: window.segment_start,
                audio_start: window.start,
                audio_end: window.end,
                transcript,
            }
        }));
        Ok(())
    }
    /// Schedules the interim decode a tick skipped while the decode this
    /// completion pass reaped was in flight.
    pub(crate) fn catch_up_interim(&mut self) -> Result<(), SessionError> {
        if self.missed_interim_tick {
            self.schedule_interim()
        } else {
            Ok(())
        }
    }
    pub(super) fn accept_scheduled_interim(
        &mut self,
        output: InterimTaskOutput,
    ) -> Result<Option<Hypothesis>, SessionError> {
        #[cfg(any(test, feature = "test-fixtures"))]
        let InterimTaskOutput::Decode {
            epoch,
            item_id,
            segment_start,
            audio_start,
            audio_end,
            transcript,
        } = output
        else {
            unreachable!("fixture interims are accepted by the fixture path");
        };
        #[cfg(not(any(test, feature = "test-fixtures")))]
        let InterimTaskOutput::Decode {
            epoch,
            item_id,
            segment_start,
            audio_start,
            audio_end,
            transcript,
        } = output;
        if self.current_epoch != Some(epoch) {
            return Ok(None);
        }
        let input = self.input.as_ref().ok_or(SessionError::NoInput)?;
        if input.item_id() != item_id {
            return Ok(None);
        }
        let transcript = match transcript {
            Ok(transcript) => transcript,
            Err(TranscribeError::Overloaded { .. }) => {
                tracing::debug!(
                    item_id = %item_id,
                    audio_start_ms = sample_millis(audio_start),
                    audio_end_ms = sample_millis(audio_end),
                    "skipped an interim tick: the transcription worker queue is full"
                );
                // The full worker queue never decoded this window, so the
                // next tick may submit it again.
                self.last_interim_end = None;
                return Ok(None);
            }
            Err(error) => return Err(SessionError::Inference(error)),
        };
        if transcript.text().is_empty() {
            return Ok(None);
        }
        let Some((snapshot, finalized)) = input.take().next_window_snapshot(
            transcript.text(),
            segment_start,
            audio_start,
            audio_end,
        ) else {
            return Ok(None);
        };
        self.take_update(item_id, snapshot, finalized, Some((audio_start, audio_end)))
    }

    /// The update for final outcomes that landed since the take's last
    /// update, so finalized text reaches the client while interim decodes
    /// are skipped as silent, come back empty, or are rejected.
    pub(crate) fn finalized_update(&mut self) -> Result<Option<Hypothesis>, SessionError> {
        let Some(input) = self.input.as_ref() else {
            return Ok(None);
        };
        let Some((snapshot, finalized)) = input.take().refreshed_snapshot(self.shown_finalized_seq)
        else {
            return Ok(None);
        };
        let item_id = input.item_id().to_owned();
        self.take_update(item_id, snapshot, finalized, None)
    }

    /// Emits `snapshot` as a hypothesis.
    /// `window` is the interim window decoded for it; a hypothesis equal to
    /// the last one keeps its revision and is sent again for a new window.
    /// An update without one reports the empty span at the latest window's
    /// end and is sent only when it changes the hypothesis; before any
    /// hypothesis, an empty snapshot counts as unchanged.
    fn take_update(
        &mut self,
        item_id: String,
        snapshot: InterimSnapshot,
        finalized: FinalizedRange,
        window: Option<(u64, u64)>,
    ) -> Result<Option<Hypothesis>, SessionError> {
        self.shown_finalized_seq = finalized.seq;
        if let Some((_, end)) = window {
            self.hypothesis_window_end = end;
        }
        let changed = self
            .last_hypothesis
            .as_ref()
            .map_or(!snapshot.is_empty(), |last| last != &snapshot);
        if changed {
            self.hypothesis_revision = self
                .hypothesis_revision
                .checked_add(1)
                .ok_or(SessionError::EpochExhausted)?;
            self.last_hypothesis = Some(snapshot.clone());
        } else if window.is_none() || self.last_hypothesis.is_none() {
            return Ok(None);
        }
        let end = self.hypothesis_window_end;
        let (audio_start, audio_end) = window.unwrap_or((end, end));
        let (transcript, finalized, agreed, tentative) = snapshot.into_parts();
        Ok(Some(Hypothesis {
            take: TakeId(item_id),
            revision: self.hypothesis_revision,
            transcript,
            finalized,
            agreed,
            tentative,
            audio_start_ms: sample_millis(audio_start),
            audio_end_ms: sample_millis(audio_end),
        }))
    }

    pub(crate) async fn finish_ready(&mut self) -> Vec<ItemResult> {
        let ready = self
            .committed
            .values()
            .filter(|item| item.finalization_finished())
            .map(|item| item.id().to_owned())
            .collect::<Vec<_>>();
        for item_id in ready {
            if let Err(error) = self.finish_finalization(&item_id).await {
                tracing::error!(
                    item_id = %item_id,
                    error = ?error,
                    "committed item finalization failed"
                );
                if let Some(item) = self.committed.get_mut(&item_id)
                    && let Some(terminal) =
                        item.failed(ItemFailure::TranscriptionFailed(error.to_string()))
                {
                    let _ = self.results.set_terminal(&item_id, terminal);
                }
            }
        }
        self.drain_results()
    }
}

fn sample_millis(samples: u64) -> u64 {
    let millis = u128::from(samples) * 1_000 / EnginePolicy::SAMPLE_RATE as u128;
    u64::try_from(millis).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[path = "schedule-tests.rs"]
mod tests;
